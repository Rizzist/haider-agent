use haider_daemon::DaemonConfig;

#[test]
fn every_daemon_launch_can_load_the_same_profile_limit_wait_setting()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store = root.path().join("store");
    std::fs::create_dir_all(&store)?;
    let mut config = DaemonConfig::new("limit-profile", &store, root.path().join("runtime"));
    config.load_profile_limit_wait_settings()?;
    assert!(config.session_hub.limit_wait_enabled);
    assert_eq!(config.session_hub.limit_wait_max_ms, None);

    std::fs::write(
        store.join("config.json"),
        r#"{"limit_wait_enabled":false,"limit_wait_max_ms":604800000}"#,
    )?;
    config.load_profile_limit_wait_settings()?;
    assert!(!config.session_hub.limit_wait_enabled);
    assert_eq!(config.session_hub.limit_wait_max_ms, Some(604_800_000));
    Ok(())
}
