//! Branch coordinators use the caller's immediate transaction. A group belongs
//! to one parent attempt, even when a guarded path revisits the same fork.
use super::*;
use crate::workflow::def::NodeConfig;
use crate::workflow::runner::branches::{decision, items, split_join};
use serde_json::json;
use WorkflowRunError::{InvalidBranchInput, InvalidPinnedGraph, InvalidTransition};

type ResultOf<T> = Result<T, WorkflowRunError>;

struct Context<'a> {
    conn: &'a Connection,
    run: &'a RunRecord,
    graph: &'a WorkflowGraph,
    now: i64,
}

pub(super) fn config<'a>(graph: &'a WorkflowGraph, key: &str) -> ResultOf<&'a NodeConfig> {
    graph
        .nodes
        .iter()
        .find(|n| n.node_key == key)
        .map(|n| &n.config)
        .ok_or(InvalidPinnedGraph)
}

pub(super) fn begin(
    conn: &Connection,
    run: &RunRecord,
    attempt: &NodeAttempt,
    now: i64,
) -> ResultOf<()> {
    let graph = pinned_graph(conn, run)?;
    let node = config(&graph, &attempt.node_key)?;
    if node.snapshot().is_some() {
        // Successful coordinators also need an out-of-transaction snapshot.
        if !matches!(node, NodeConfig::Join(_))
            || conn.query_row(
                "SELECT result='ok' FROM branch_groups WHERE run_id=?1 AND join_node=?2
             AND parent_branch_id=?3 AND join_attempt=?4",
                params![
                    run.run_id,
                    attempt.node_key,
                    attempt.branch_id,
                    attempt.attempt
                ],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(());
        }
    }
    coordinate(conn, run, &graph, attempt, now)
}

pub(super) fn coordinate(
    conn: &Connection,
    run: &RunRecord,
    graph: &WorkflowGraph,
    attempt: &NodeAttempt,
    now: i64,
) -> ResultOf<()> {
    let ctx = Context {
        conn,
        run,
        graph,
        now,
    };
    match config(graph, &attempt.node_key)? {
        NodeConfig::Split(_) | NodeConfig::Foreach(_) => ctx.fork(attempt),
        NodeConfig::Join(_) => {
            // The aggregate is generated solely by release(), never by a worker.
            let aggregate: Value =
                serde_json::from_str(&ctx.input(attempt)?.ok_or(InvalidTransition)?)?;
            let id = aggregate["group_id"].as_i64().ok_or(InvalidTransition)?;
            let port: String = conn
                .query_row(
                    "SELECT result FROM branch_groups WHERE group_id=?1 AND run_id=?2
                 AND join_node=?3 AND parent_branch_id=?4 AND join_attempt=?5 AND result IS NOT NULL",
                    params![id, run.run_id, attempt.node_key, attempt.branch_id, attempt.attempt],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(InvalidTransition)?;
            apply_settlement(
                conn,
                run,
                attempt,
                &Settlement {
                    status: "succeeded",
                    port: &port,
                    output: Some(&aggregate),
                    error: None,
                },
                now,
            )
        }
        _ => Ok(()),
    }
}

impl Context<'_> {
    fn input(&self, a: &NodeAttempt) -> ResultOf<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT input_json FROM node_runs WHERE run_id=?1
             AND node_key=?2 AND branch_id=?3 AND attempt=?4",
            params![self.run.run_id, a.node_key, a.branch_id, a.attempt],
            |r| r.get(0),
        )?)
    }

    fn limit(&self) -> ResultOf<i64> {
        let definition = get_version(self.conn, &self.run.def_id, self.run.def_version)?
            .ok_or(InvalidPinnedGraph)?;
        for raw in [&self.run.settings_json, &definition.settings_json] {
            let settings: Value = serde_json::from_str(raw)?;
            if let Some(limit) = settings.get("max_concurrency") {
                return limit.as_i64().filter(|n| *n > 0).ok_or(InvalidBranchInput);
            }
        }
        i64::try_from(crate::dispatcher::DispatcherConfig::from_env().concurrency)
            .map_err(|_| InvalidBranchInput)
    }

    fn list(&self, a: &NodeAttempt, reference: &str) -> ResultOf<Vec<Value>> {
        let input = serde_json::from_str(&self.run.input_json)?;
        items(reference, &input, |key| {
            let raw: Option<String> = self
                .conn
                .query_row(
                    "SELECT output_json FROM node_runs
                 WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND status='succeeded'
                 ORDER BY attempt DESC LIMIT 1",
                    params![self.run.run_id, key, a.branch_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            Ok(raw.map(|s| serde_json::from_str(&s)).transpose()?)
        })
    }

    fn edge(&self, a: &NodeAttempt, port: &str) -> ResultOf<&WorkflowEdge> {
        match runner::settlement_route(self.graph, &a.node_key, Some(port))? {
            SettlementRoute::Follow(edge) => Ok(edge),
            _ => Err(InvalidPinnedGraph),
        }
    }

    fn fork(&self, a: &NodeAttempt) -> ResultOf<()> {
        if a.branch_id != "main" {
            return Err(InvalidPinnedGraph);
        }
        let (join, port) = match config(self.graph, &a.node_key)? {
            NodeConfig::Foreach(_) => {
                let done = self.edge(a, "done")?;
                (
                    follow_edge(self.conn, self.run, &a.branch_id, done)?.node_key,
                    "done",
                )
            }
            NodeConfig::Split(_) => (split_join(self.graph, &a.node_key)?.to_owned(), ""),
            _ => return Err(InvalidPinnedGraph),
        };
        let limit = self.limit()?;
        let id: i64 = self.conn.query_row(
            "INSERT INTO branch_groups(run_id,def_id,def_version,source_node,
                parent_branch_id,source_attempt,join_node,max_concurrency)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8) RETURNING group_id",
            params![
                self.run.run_id,
                self.run.def_id,
                self.run.def_version,
                a.node_key,
                a.branch_id,
                a.attempt,
                join,
                limit
            ],
            |r| r.get(0),
        )?;
        self.populate(a, id)?;
        let settlement = Settlement {
            status: "succeeded",
            port,
            output: None,
            error: None,
        };
        expect_changed(write_settlement(
            self.conn,
            &self.run.run_id,
            a,
            &settlement,
            None,
            self.now,
        )?)?;
        self.pump(id)
    }

    fn populate(&self, a: &NodeAttempt, id: i64) -> ResultOf<()> {
        let mut insert = self.conn.prepare(
            "INSERT INTO branch_tokens(group_id,run_id,branch_id,ordinal,edge_id,target_node,input_json,status)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'pending')")?;
        let mut token = |index: usize,
                         edge: &WorkflowEdge,
                         target: &str,
                         input: Option<&str>|
         -> ResultOf<()> {
            expect_changed(insert.execute(params![
                id,
                self.run.run_id,
                format!("branch:{id}:{index}"),
                i64::try_from(index).map_err(|_| InvalidBranchInput)?,
                edge.edge_id,
                target,
                input
            ])?)
        };
        if let NodeConfig::Foreach(cfg) = config(self.graph, &a.node_key)? {
            let values = self.list(a, &cfg.items)?;
            if !values.is_empty() {
                let edge = self.edge(a, "item")?;
                let next = follow_edge(self.conn, self.run, &a.branch_id, edge)?;
                for (index, value) in values.iter().enumerate() {
                    token(index, edge, &next.node_key, Some(&value.to_string()))?;
                }
            }
        } else {
            let input = self.input(a)?;
            let mut edges: Vec<_> = self
                .graph
                .edges
                .iter()
                .filter(|e| e.from_node == a.node_key)
                .collect();
            edges.sort_by_key(|e| &e.edge_id);
            for (index, edge) in edges.into_iter().enumerate() {
                let next = follow_edge(self.conn, self.run, &a.branch_id, edge)?;
                token(index, edge, &next.node_key, input.as_deref())?;
            }
        }
        Ok(())
    }
}

struct Group {
    id: i64,
    join: String,
    parent: String,
    cap: i64,
    result: Option<String>,
}

impl Context<'_> {
    fn group(&self, id: i64) -> ResultOf<Group> {
        Ok(self.conn.query_row(
            "SELECT join_node,parent_branch_id,max_concurrency,result FROM branch_groups
             WHERE group_id=?1 AND run_id=?2",
            params![id, self.run.run_id],
            |r| {
                Ok(Group {
                    id,
                    join: r.get(0)?,
                    parent: r.get(1)?,
                    cap: r.get(2)?,
                    result: r.get(3)?,
                })
            },
        )?)
    }

    fn pump(&self, id: i64) -> ResultOf<()> {
        let group = self.group(id)?;
        let NodeConfig::Join(cfg) = config(self.graph, &group.join)? else {
            return Err(InvalidPinnedGraph);
        };
        let (total, mut settled, failed, mut active): (u32, u32, u32, u32) = self.conn.query_row(
            "SELECT count(*), count(*) FILTER (WHERE status IN ('succeeded','failed')),
             count(*) FILTER (WHERE status='failed'),count(*) FILTER (WHERE status IN ('active','cancelling'))
             FROM branch_tokens WHERE group_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if group.result.is_some() {
            if active == 0 {
                self.release(&group)?;
            }
            return Ok(());
        }
        loop {
            if let Some(port) = decision(
                &cfg.wait_for,
                total as usize,
                settled as usize,
                failed as usize,
            ) {
                expect_changed(self.conn.execute(
                    "UPDATE branch_groups SET result=?2 WHERE group_id=?1 AND result IS NULL",
                    params![id, port],
                )?)?;
                if self.cancel_rest(id)? == 0 {
                    self.release(&group)?;
                }
                return Ok(());
            }
            if i64::from(active) >= group.cap || active + settled >= total {
                return Ok(());
            }
            if self.admit(&group)? {
                active += 1;
            } else {
                settled += 1;
            }
        }
    }

    // An edge directly into the join is already settled. It has no executor.
    fn admit(&self, g: &Group) -> ResultOf<bool> {
        let (branch, target, input): (String, String, Option<String>) = self.conn.query_row(
            "SELECT branch_id,target_node,input_json FROM branch_tokens
             WHERE group_id=?1 AND status='pending' ORDER BY ordinal LIMIT 1",
            [g.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let direct = target == g.join;
        if !direct {
            if matches!(
                config(self.graph, &target)?,
                NodeConfig::Join(_) | NodeConfig::Split(_) | NodeConfig::Foreach(_)
            ) {
                return Err(InvalidPinnedGraph);
            }
            let next = NodeAttempt {
                node_key: target,
                branch_id: branch.clone(),
                attempt: 1,
            };
            insert_ready_attempt(self.conn, self.run, &next, input.as_deref(), self.now)?;
        }
        expect_changed(self.conn.execute(
            "UPDATE branch_tokens SET status=CASE WHEN ?3 THEN 'succeeded' ELSE 'active' END,
             output_json=CASE WHEN ?3 THEN input_json END
             WHERE run_id=?1 AND branch_id=?2 AND status='pending'",
            params![self.run.run_id, branch, direct],
        )?)?;
        Ok(!direct)
    }

    // A running executor retains ownership until it reports back. Never release
    // the parent while a losing branch can still perform work.
    fn cancel_rest(&self, id: i64) -> ResultOf<usize> {
        let mut stmt = self.conn.prepare(
            "SELECT n.node_key,n.branch_id,n.attempt,n.status FROM node_runs n
             JOIN branch_tokens b USING(run_id,branch_id) WHERE b.group_id=?1 AND b.status='active'
             AND n.status IN ('ready','running','awaiting_continue') ORDER BY b.ordinal",
        )?;
        let attempts = stmt
            .query_map([id], |r| {
                Ok((
                    NodeAttempt {
                        node_key: r.get(0)?,
                        branch_id: r.get(1)?,
                        attempt: r.get(2)?,
                    },
                    r.get::<_, NodeRunStatus>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut waiting = 0;
        for (a, status) in attempts {
            let state = if status == NodeRunStatus::Running {
                enqueue_follow_up(
                    self.conn,
                    &self.run.run_id,
                    "node.cancel_requested",
                    &a,
                    self.now,
                )?;
                waiting += 1;
                "cancelling"
            } else {
                if status == NodeRunStatus::AwaitingContinue {
                    self.cancel_node(&a, "awaiting_continue")?;
                } else {
                    self.cancel_node(&a, "ready")?;
                }
                "cancelled"
            };
            expect_changed(self.conn.execute(
                "UPDATE branch_tokens SET status=?3
                 WHERE group_id=?1 AND branch_id=?2 AND status='active'",
                params![id, a.branch_id, state],
            )?)?;
        }
        self.conn.execute(
            "UPDATE branch_tokens SET status='cancelled' WHERE group_id=?1 AND status='pending'",
            [id],
        )?;
        Ok(waiting)
    }

    fn cancel_node(&self, a: &NodeAttempt, status: &str) -> ResultOf<()> {
        expect_changed(self.conn.execute(
            "UPDATE node_runs SET status='cancelled',finished_at=?5 WHERE run_id=?1 AND node_key=?2
             AND branch_id=?3 AND attempt=?4 AND status=?6",
            params![
                self.run.run_id,
                a.node_key,
                a.branch_id,
                a.attempt,
                self.now,
                status
            ],
        )?)
    }

    fn release(&self, g: &Group) -> ResultOf<()> {
        let mut stmt = self.conn.prepare(
            "SELECT status,output_json FROM branch_tokens WHERE group_id=?1 ORDER BY ordinal",
        )?;
        let mut rows = stmt.query([g.id])?;
        let mut results = Vec::new();
        while let Some(row) = rows.next()? {
            let status: String = row.get(0)?;
            if !matches!(status.as_str(), "succeeded" | "failed" | "cancelled") {
                return Err(InvalidTransition);
            }
            let output: Option<String> = row.get(1)?;
            let value = output
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()?;
            results.push(json!({"status":status,"output":value}));
        }
        let input = json!({"group_id":g.id,"branches":results});
        let next = next_attempt(self.conn, self.run, &g.parent, &g.join)?;
        let after_rerun = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_reruns WHERE run_id=?1 AND join_group_id=?2)",
            params![self.run.run_id, g.id],
            |row| row.get(0),
        )?;
        insert_attempt(
            self.conn,
            self.run,
            &next,
            Some(&input.to_string()),
            self.now,
            after_rerun,
        )?;
        expect_changed(self.conn.execute(
            "UPDATE branch_groups SET join_attempt=?2 WHERE group_id=?1 AND join_attempt IS NULL",
            params![g.id, next.attempt],
        )?)
    }
}

pub(super) fn acknowledge_cancel(
    conn: &Connection,
    run: &RunRecord,
    graph: &WorkflowGraph,
    a: &NodeAttempt,
    now: i64,
) -> ResultOf<bool> {
    if a.branch_id == "main" {
        return Ok(false);
    }
    let id: Option<i64> = conn
        .query_row(
            "UPDATE branch_tokens SET status='cancelled' WHERE run_id=?1 AND branch_id=?2
         AND status='cancelling' RETURNING group_id",
            params![run.run_id, a.branch_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(false) };
    let ctx = Context {
        conn,
        run,
        graph,
        now,
    };
    ctx.cancel_node(a, "running")?;
    ctx.pump(id)?;
    touch_run(conn, &run.run_id, now)?;
    Ok(true)
}

pub(super) fn advance(
    conn: &Connection,
    run: &RunRecord,
    graph: &WorkflowGraph,
    a: &NodeAttempt,
    route: &SettlementRoute<'_>,
    output: Option<&str>,
    now: i64,
) -> ResultOf<()> {
    let ctx = Context {
        conn,
        run,
        graph,
        now,
    };
    let (id, join): (i64, String) = conn.query_row(
        "SELECT b.group_id,g.join_node FROM branch_tokens b JOIN branch_groups g USING(group_id,run_id)
         WHERE b.run_id=?1 AND b.branch_id=?2 AND b.status='active' AND g.result IS NULL",
        params![run.run_id, a.branch_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?.ok_or(InvalidTransition)?;
    let terminal_failure = match route {
        SettlementRoute::Finish(outcome) => *outcome != EndOutcome::Succeeded,
        SettlementRoute::Follow(edge) => {
            let next = follow_edge(conn, run, &a.branch_id, edge)?;
            if next.node_key != join {
                if matches!(
                    config(graph, &next.node_key)?,
                    NodeConfig::Join(_) | NodeConfig::Split(_) | NodeConfig::Foreach(_)
                ) {
                    return Err(InvalidPinnedGraph);
                }
                insert_attempt(
                    conn,
                    run,
                    &next,
                    output,
                    now,
                    controls::is_rerun(conn, run, a)?,
                )?;
                return touch_run(conn, &run.run_id, now);
            }
            false
        }
    };
    expect_changed(conn.execute(
        "UPDATE branch_tokens SET output_json=?3,status=CASE WHEN ?4 OR EXISTS(
           SELECT 1 FROM node_runs WHERE run_id=?1 AND branch_id=?2 AND (status='failed' OR port='fail')
         ) THEN 'failed' ELSE 'succeeded' END WHERE run_id=?1 AND branch_id=?2 AND status='active'",
        params![run.run_id,a.branch_id,output,terminal_failure])?)?;
    // Carry this rerun boundary across sibling settlement and restart.
    conn.execute(
        "UPDATE workflow_reruns SET join_group_id=?5
         WHERE run_id=?1 AND node_key=?2 AND branch_id=?3 AND attempt=?4",
        params![run.run_id, a.node_key, a.branch_id, a.attempt, id],
    )?;
    ctx.pump(id)?;
    touch_run(conn, &run.run_id, now)
}
