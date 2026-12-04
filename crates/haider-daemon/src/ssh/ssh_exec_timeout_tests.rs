use std::time::Duration;

#[test]
fn autobackground_ssh_interim_wall_and_explicit_millisecond_deadline() {
    assert_eq!(
        super::runtime::command_timeout(None),
        Duration::from_secs(600)
    );
    assert_eq!(
        super::runtime::command_timeout(Some(Duration::from_millis(17))),
        Duration::from_millis(17)
    );
    assert_eq!(
        super::runtime::command_timeout(Some(Duration::from_secs(86401))),
        Duration::from_secs(86400)
    );
}
