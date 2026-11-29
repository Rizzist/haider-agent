#![allow(clippy::expect_used)]
//! A dead prior-life PID and a portable gate for overlapping recovery reads.

use haider_tools::PidLiveness;
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::Notify;

pub(crate) const DEAD_PRIOR_PID: i32 = 999_999_990;

#[derive(Clone, Default)]
pub(crate) struct RecoveryGate {
    pub(crate) entered: Arc<Notify>,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl RecoveryGate {
    pub(crate) fn probe(&self, pid: i32) -> PidLiveness {
        assert_eq!(pid, DEAD_PRIOR_PID);
        self.entered.notify_one();
        let (released, changed) = &*self.released;
        let released = released.lock().expect("recovery gate");
        let (released, _) = changed
            .wait_timeout_while(
                released,
                haider_platform::TEST_WAIT_TIMEOUT.saturating_mul(2),
                |released| !*released,
            )
            .expect("wait for recovery release");
        assert!(*released, "the fixture must release its recovery owner");
        // This seam never signals a numeric process group. The test stages
        // only a dead prior-life PID, with no actual child to own or leak.
        PidLiveness::Dead
    }

    pub(crate) fn release(&self) {
        let (released, changed) = &*self.released;
        *released.lock().expect("release recovery gate") = true;
        changed.notify_all();
    }
}
