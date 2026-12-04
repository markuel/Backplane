//! The task that keeps the checkpoints (ckpt.rs) fresh while the hub runs.
use crate::ckpt::*;
use std::sync::Arc;

/// Keeps the checkpoints fresh while the hub runs: the line index and the read model as they are (when no write is between them and the log),
/// the policies' fold brought forward from its own file, and every registered fold. The first round waits for the hub to settle; a round that
/// finds nothing new writes nothing.
pub fn start(hub: Arc<crate::hub::Hub>) {
    tokio::spawn(async move {
        let mut wait = std::env::var("BACKPLANE_CKPT_INITIAL_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|s| s.clamp(1, 600))
            .unwrap_or(10);
        let mut last_n: Option<usize> = None;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await; wait = 120;
            let n = hub.store.len();
            if last_n == Some(n) { continue }
            let h = hub.clone();
            if let Ok(saved_n) = tokio::task::spawn_blocking(move || round(&h)).await {
                if let Some(done) = saved_n { last_n = Some(done); }
            }
        }
    });
}
fn round(hub: &crate::hub::Hub) -> Option<usize> {
    let t = std::time::Instant::now();
    let n = hub.store.len();
    if let Err(e) = hub.store.save_index() { eprintln!("checkpoint: index not saved: {e:#}") }
    // Serialize under `hub.model`, then release the lock before disk write + fsync so slow disk flushes
    // never stall concurrent hub requests or event commits.
    let prepared = {
        let m = hub.model.blocking_lock();
        m.prepare_save(&hub.store)
    };
    let model_ok = match prepared {
        Ok(Some(payload)) => match crate::model::Model::write_save(payload) {
            Ok(()) => true,
            Err(e) => { eprintln!("checkpoint: model not saved: {e:#}"); false }
        },
        Ok(None) => false,
        Err(e) => { eprintln!("checkpoint: model not saved: {e:#}"); false }
    };
    crate::statehost::refresh_state(&hub.store, 5_000);
    run_savers(&hub.store);
    eprintln!("checkpoint: saved through {n} lines in {} ms", t.elapsed().as_millis());
    model_ok.then_some(n)
}

