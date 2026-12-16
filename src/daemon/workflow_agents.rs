//! The dispatcher persists intent only. Each workflow thread has its own
//! LocalSet so synchronous approval never stalls ingress or the main TUI.
use crate::agent::WorkflowSession;
use crate::config::AppConfig;
use crate::store::{now_unix, runs::AgentJob, Db};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(250);
const REMINDER: &str = concat!(
    "No valid completion received. Call complete_node now with a declared port, ",
    "summary and schema-valid outputs."
);

pub(super) async fn drive(db: Db, config: AppConfig) {
    while db.interrupt_started_agents().is_err() {
        tokio::time::sleep(POLL).await;
    }
    let limit = crate::dispatcher::DEFAULT_DISPATCH_CONCURRENCY;
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        while tasks.len() < limit {
            let Ok(Some(job)) = db.take_agent_job() else {
                break;
            };
            tasks.spawn_local(worker(db.clone(), config.clone(), std::sync::Arc::new(job)));
        }
        tokio::select! {
            _=tasks.join_next(), if !tasks.is_empty()=>{},
            _=tokio::time::sleep(POLL)=>{},
        }
    }
}

async fn worker(db: Db, config: AppConfig, job: std::sync::Arc<AgentJob>) {
    let worker = db.clone();
    let claimed = job.clone();
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let reason = tokio::task::spawn_blocking(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return "runtime_unavailable";
        };
        tokio::task::LocalSet::new().block_on(&runtime, async {
            tokio::select! {
                _=stop=>"agent_interrupted",
                reason=execute(&worker,&config,&claimed)=>reason,
            }
        })
    })
    .await
    .unwrap_or("agent_interrupted");
    drop(shutdown);
    while db.fail_agent(&job, reason, now_unix()).is_err() {
        tokio::time::sleep(POLL).await;
    }
}

async fn execute(db: &Db, config: &AppConfig, job: &AgentJob) -> &'static str {
    let Ok(Some(role)) = db.get_agent_role(&job.role, job.version) else {
        return "role_unavailable";
    };
    let Ok(secs) = u64::try_from(job.deadline.saturating_sub(now_unix())) else {
        return "agent_timeout";
    };
    if secs == 0 {
        return "agent_timeout";
    }
    let Some(deadline) = tokio::time::Instant::now().checked_add(Duration::from_secs(secs)) else {
        return "invalid_timeout";
    };
    let launch = WorkflowSession::launch(config, db.clone(), role, job.model.clone());
    let mut session = match tokio::time::timeout_at(deadline, launch).await {
        Ok(Ok(session)) => session,
        Ok(Err(_)) => return "agent_launch_failed",
        Err(_) => return "agent_timeout",
    };
    let reason = if db.bind_agent(job, session.thread_id()).is_err() {
        "agent_binding_failed"
    } else {
        tokio::time::timeout_at(deadline, turns(db, job, &mut session))
            .await
            .unwrap_or("agent_timeout")
    };
    session.shutdown().await;
    reason
}

async fn turns(db: &Db, job: &AgentJob, session: &mut WorkflowSession) -> &'static str {
    let thread = session.thread_id().to_owned();
    for prompt in [job.brief.as_str(), REMINDER] {
        if !db.agent_active(&thread) {
            return "agent_inactive";
        }
        let turn = session.turn(prompt);
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result=&mut turn=>{
                    if result.is_err(){return "agent_turn_failed"}
                    break;
                }
                _=tokio::time::sleep(POLL)=>{
                    if !db.agent_active(&thread){return "agent_inactive"}
                }
            }
        }
        if !matches!(db.agent_pending(job), Ok(true)) {
            return "agent_inactive";
        }
    }
    "no_completion"
}
