//! Sealed journal reads.
//!
//! A reader that captured a durable head must request only the rows that seal
//! admits. Requesting a full page lets a concurrent writer's later rows be
//! fetched and decoded only to be dropped, so a one-row advance can cost a
//! page. Every daemon reader with an explicit `through`/high-water bound goes
//! through [`limit`] (and [`read`] where the plain page read applies); later
//! facts stay durable and are read by the next reader that seals a newer head.

use haider_core::StoreHandle;
use haider_platform::phase_trace::StoreReadCaller;
use haider_protocol::envelope::RawEnvelope;
use haider_protocol::error::HaiderError;
use haider_protocol::ids::SessionId;

/// Rows one page may request after `after_seq` without passing `through_seq`.
pub(crate) fn limit(after_seq: u64, through_seq: u64, page_rows: usize) -> usize {
    haider_core::sealed_read_limit(after_seq, through_seq, page_rows)
}

/// Reads one page of a sealed suffix: never more rows than the seal admits.
pub(crate) async fn read<S: StoreHandle + ?Sized>(
    store: &S,
    caller: StoreReadCaller,
    session_id: &SessionId,
    after_seq: u64,
    through_seq: u64,
    page_rows: usize,
) -> Result<Vec<RawEnvelope>, HaiderError> {
    let page = store
        .read_for(
            caller,
            session_id,
            after_seq,
            limit(after_seq, through_seq, page_rows),
        )
        .await?;
    observed(&page, through_seq);
    Ok(page)
}

/// Records a page fetched under a seal. Test builds count fetched rows and any
/// row past the seal so call-site tests can prove the bound; release builds do
/// nothing.
pub(crate) fn observed(page: &[RawEnvelope], through_seq: u64) {
    #[cfg(test)]
    STATS.with(|stats| {
        let mut current = stats.get();
        current.reads = current.reads.saturating_add(1);
        current.rows = current.rows.saturating_add(page.len());
        current.beyond_seal = current.beyond_seal.saturating_add(
            page.iter()
                .filter(|envelope| envelope.seq > through_seq)
                .count(),
        );
        stats.set(current);
    });
    #[cfg(not(test))]
    let _ = (page, through_seq);
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SealedReadStats {
    pub(crate) reads: usize,
    pub(crate) rows: usize,
    pub(crate) beyond_seal: usize,
}

#[cfg(test)]
thread_local! {
    static STATS: std::cell::Cell<SealedReadStats> =
        const { std::cell::Cell::new(SealedReadStats { reads: 0, rows: 0, beyond_seal: 0 }) };
}

/// Returns and clears this thread's sealed-read counters.
#[cfg(test)]
pub(crate) fn take_stats() -> SealedReadStats {
    STATS.with(|stats| stats.replace(SealedReadStats::default()))
}
