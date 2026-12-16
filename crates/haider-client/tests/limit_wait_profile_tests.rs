use haider_client::profile::{PROFILE_CONFIG_FILE, resolve_limit_wait_settings_for};

#[test]
fn profile_limit_wait_setting_defaults_to_uncapped_and_accepts_opt_out_or_bound()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    assert_eq!(resolve_limit_wait_settings_for(root.path())?, (true, None));
    std::fs::write(
        root.path().join(PROFILE_CONFIG_FILE),
        r#"{"limit_wait_enabled":false,"limit_wait_max_ms":60000}"#,
    )?;
    assert_eq!(
        resolve_limit_wait_settings_for(root.path())?,
        (false, Some(60_000))
    );
    std::fs::write(
        root.path().join(PROFILE_CONFIG_FILE),
        r#"{"limit_wait_enabled":true,"limit_wait_max_ms":604800000}"#,
    )?;
    assert_eq!(
        resolve_limit_wait_settings_for(root.path())?,
        (true, Some(604_800_000))
    );
    Ok(())
}

#[test]
fn profile_limit_wait_setting_rejects_zero_or_malformed_values()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    for text in [
        r#"{"limit_wait_max_ms":0}"#,
        r#"{"limit_wait_enabled":"yes"}"#,
        r#"{"limit_wait_max_ms":-1}"#,
    ] {
        std::fs::write(root.path().join(PROFILE_CONFIG_FILE), text)?;
        assert!(
            resolve_limit_wait_settings_for(root.path()).is_err(),
            "{text}"
        );
    }
    Ok(())
}
