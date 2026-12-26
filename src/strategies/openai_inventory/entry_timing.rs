//! Per-request diagnostics. No wall clock measurements here authorize a trade.
//! A worker inherits only the submitting operation's scope. A cancelled or
//! timed-out future records the interval up to cancellation, never a fill.
use super::*;
use std::sync::Mutex;
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub(crate) enum EntryStep {
    Preflight,
    Send,
    Orders,
    Fills,
}

#[derive(Clone)]
pub(super) struct Context {
    preflight: Option<u64>,
    steps: Arc<Mutex<[Option<u64>; 4]>>,
}

tokio::task_local! {
    static CURRENT: Context;
}

pub(super) fn current() -> Option<Context> {
    CURRENT.try_with(Clone::clone).ok()
}

pub(super) async fn in_worker<F: Future>(trace: Option<Context>, work: F) -> F::Output {
    match trace {
        Some(t) => CURRENT.scope(t, work).await,
        None => work.await,
    }
}

pub(crate) fn entry_preflight_ms() -> Option<u64> {
    CURRENT.try_with(|c| c.preflight).ok().flatten()
}

struct Timer(Context, EntryStep, Instant);
impl Drop for Timer {
    fn drop(&mut self) {
        let mut steps = self.0.steps.lock().unwrap_or_else(|p| p.into_inner());
        add(&mut steps[self.1 as usize], elapsed(self.2));
    }
}

pub(crate) async fn timed_entry_step<F: Future>(step: EntryStep, work: F) -> F::Output {
    let _timer = current().map(|trace| Timer(trace, step, Instant::now()));
    work.await
}

fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}
fn add(total: &mut Option<u64>, ms: u64) {
    *total = Some(total.unwrap_or_default().saturating_add(ms));
}

pub(crate) struct Elapsed {
    ms: u64,
    steps: [Option<u64>; 4],
}

pub(crate) async fn measure<F: Future>(preflight: Option<u64>, work: F) -> (F::Output, Elapsed) {
    let trace = Context {
        preflight,
        steps: Default::default(),
    };
    let start = Instant::now();
    let reply = CURRENT.scope(trace.clone(), work).await;
    let steps = *trace.steps.lock().unwrap_or_else(|p| p.into_inner());
    (
        reply,
        Elapsed {
            ms: elapsed(start),
            steps,
        },
    )
}

impl EntryTiming {
    fn leg(&mut self, v: Venue) -> &mut EntryLegTiming {
        match v {
            Venue::Lighter => &mut self.lighter,
            Venue::Entropy => &mut self.entropy,
        }
    }
    pub(crate) fn account(&mut self, v: Venue, d: Elapsed) {
        add(&mut self.leg(v).accounts_ms, d.ms);
    }
    pub(crate) fn record(&mut self, r: &OrderRequest, lookup: bool, d: Elapsed) {
        let leg = self.leg(r.venue);
        for (dst, src) in [
            &mut leg.preflight_ms,
            &mut leg.send_ms,
            &mut leg.orders_ms,
            &mut leg.fills_ms,
        ]
        .into_iter()
        .zip(d.steps)
        {
            if let Some(ms) = src {
                add(dst, ms);
            }
        }
        if lookup {
            leg.lookup_count = leg.lookup_count.saturating_add(1);
            add(&mut leg.lookup_ms, d.ms);
        } else if r.reduce_only {
            add(&mut self.rollback_submit_ms, d.ms);
        } else if r.id.ends_with("-v2-entry-complete") {
            self.completion_submit_ms = Some(d.ms);
        } else {
            leg.submit_ms = Some(d.ms);
        }
    }
}
