use super::*;

fn lookup_of(pairs: &[(&str, &str)]) -> impl FnMut(&str) -> Option<String> {
    let map: std::collections::HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name: &str| map.get(name).cloned()
}

#[test]
fn config_defaults_and_overrides() {
    let dir = PathBuf::from("/tmp/ember-data");
    let config =
        DaemonConfig::from_lookup(dir.clone(), DispatcherConfig::default(), lookup_of(&[]));
    assert_eq!(config.drain_timeout, Duration::from_secs(30));
    assert_eq!(config.log.max_bytes, 4 * 1024 * 1024);
    assert_eq!(config.log.backups, 3);
    assert_eq!(config.log.path, dir.join("logs").join("daemon.log"));

    let config = DaemonConfig::from_lookup(
        dir.clone(),
        DispatcherConfig::default(),
        lookup_of(&[
            ("EMBER_DAEMON_DRAIN_SECS", "1"),
            ("EMBER_DAEMON_LOG_MAX_BYTES", "512"),
            ("EMBER_DAEMON_LOG_BACKUPS", "0"),
        ]),
    );
    assert_eq!(config.drain_timeout, Duration::from_secs(1));
    assert_eq!(config.log.max_bytes, 512);
    assert_eq!(config.log.backups, 0);

    // Garbage and negatives fall back per setting.
    let config = DaemonConfig::from_lookup(
        dir,
        DispatcherConfig::default(),
        lookup_of(&[
            ("EMBER_DAEMON_DRAIN_SECS", "-5"),
            ("EMBER_DAEMON_LOG_MAX_BYTES", "big"),
            ("EMBER_DAEMON_LOG_BACKUPS", ""),
        ]),
    );
    assert_eq!(config.drain_timeout, Duration::from_secs(30));
    assert_eq!(config.log.max_bytes, 4 * 1024 * 1024);
    assert_eq!(config.log.backups, 3);
}

#[test]
fn http_bind_requires_http_ingress_feature() {
    // No --http: always fine, whatever the build features.
    assert!(validate_http_request(&None).is_ok());
    let bind = Some("127.0.0.1:8787".to_string());
    if cfg!(feature = "http-ingress") {
        assert!(validate_http_request(&bind).is_ok());
    } else {
        assert!(matches!(
            validate_http_request(&bind),
            Err(DaemonError::HttpIngressDisabled)
        ));
    }
}

#[test]
fn exit_names_are_stable() {
    assert_eq!(DaemonExit::Drained.as_str(), "drained");
    assert_eq!(DaemonExit::DrainTimeout.as_str(), "drain_timeout");
}
