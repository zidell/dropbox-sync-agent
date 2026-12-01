use crate::engine::Engine;
use anyhow::{Context, Result};
use notify::{Config, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const INITIAL_RETRY_INTERVAL: Duration = Duration::from_secs(10);
const REMOTE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const DEBOUNCE: Duration = Duration::from_millis(500);
const CHANNEL_CAPACITY: usize = 4096;
const LOOP_STALL_TOLERANCE: Duration = Duration::from_secs(2);

fn watcher_config() -> Config {
    Config::default().with_event_kinds(EventKindMask::CORE)
}

fn missed_runtime_interval(timeout: Duration, monotonic: Duration, wall: Duration) -> bool {
    let deadline = timeout + LOOP_STALL_TOLERANCE;
    monotonic > deadline || wall > deadline
}

pub fn run(mut engine: Engine, stop: Arc<AtomicBool>) -> Result<()> {
    let (sender, receiver) = sync_channel::<notify::Result<Event>>(CHANNEL_CAPACITY);
    let overflow = Arc::new(AtomicBool::new(false));
    let callback_overflow = Arc::clone(&overflow);
    let mut watcher = RecommendedWatcher::new(
        move |event| {
            if let Err(TrySendError::Full(_)) = sender.try_send(event) {
                callback_overflow.store(true, Ordering::Release);
            }
        },
        watcher_config(),
    )?;
    watcher
        .watch(&engine.config.root, RecursiveMode::Recursive)
        .with_context(|| format!("watch {}", engine.config.root.display()))?;

    let result = loop {
        match engine.full_cycle() {
            Ok(result) => break result,
            Err(error) => eprintln!(
                "initial sync failed; retrying in {} seconds: {error:#}",
                INITIAL_RETRY_INTERVAL.as_secs()
            ),
        }
        let retry_deadline = Instant::now() + INITIAL_RETRY_INTERVAL;
        while Instant::now() < retry_deadline {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(250));
        }
    };
    eprintln!(
        "initial sync ready: initialized={} remote_events={} local_changes={}",
        result.initialized, result.remote_events, result.local_changes
    );

    let longpoll = engine.longpoll_client()?;
    let (remote_request_sender, remote_request_receiver) = sync_channel::<String>(1);
    let (remote_result_sender, remote_result_receiver) = sync_channel(1);
    thread::spawn(move || {
        while let Ok(cursor) = remote_request_receiver.recv() {
            if remote_result_sender.send(longpoll.wait(&cursor)).is_err() {
                break;
            }
        }
    });
    remote_request_sender.send(engine.cursor()?)?;

    let mut pending_paths = BTreeSet::<PathBuf>::new();
    let mut debounce_at: Option<Instant> = None;
    let mut remote_in_flight = true;
    let mut next_remote_request: Option<Instant> = None;
    let mut next_remote_retry: Option<Instant> = None;
    let mut recovery_required = false;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let mut timeout = Duration::from_secs(1);
        if let Some(deadline) = debounce_at {
            timeout = timeout.min(deadline.saturating_duration_since(now));
        }
        if let Some(deadline) = next_remote_request {
            timeout = timeout.min(deadline.saturating_duration_since(now));
        }
        if let Some(deadline) = next_remote_retry {
            timeout = timeout.min(deadline.saturating_duration_since(now));
        }
        let wait_started = Instant::now();
        let wall_wait_started = SystemTime::now();
        match receiver.recv_timeout(timeout) {
            Ok(Ok(event)) => {
                if event.need_rescan() {
                    overflow.store(true, Ordering::Release);
                } else {
                    pending_paths.extend(event.paths);
                    debounce_at = Some(Instant::now() + DEBOUNCE);
                }
            }
            Ok(Err(error)) => {
                eprintln!("watcher error: {error}");
                overflow.store(true, Ordering::Release);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                overflow.store(true, Ordering::Release);
            }
        }
        let monotonic_wait = wait_started.elapsed();
        let wall_wait = SystemTime::now()
            .duration_since(wall_wait_started)
            .unwrap_or_default();
        if missed_runtime_interval(timeout, monotonic_wait, wall_wait) {
            recovery_required = true;
            next_remote_retry = Some(Instant::now());
        }

        if overflow.swap(false, Ordering::AcqRel) {
            pending_paths.clear();
            debounce_at = None;
            while receiver.try_recv().is_ok() {}
            match engine.full_cycle() {
                Ok(result) => eprintln!(
                    "watcher recovery scan complete: remote_events={} local_changes={}",
                    result.remote_events, result.local_changes
                ),
                Err(error) => eprintln!("watcher recovery failed: {error:#}"),
            }
        }

        if debounce_at.is_some_and(|deadline| Instant::now() >= deadline) {
            let paths = std::mem::take(&mut pending_paths);
            debounce_at = None;
            if !paths.is_empty() {
                match engine.process_paths(&paths) {
                    Ok(changes) if changes > 0 => {
                        eprintln!("local watcher sync complete: changes={changes}")
                    }
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!("local event sync failed: {error:#}");
                        overflow.store(true, Ordering::Release);
                    }
                }
            }
        }

        if let Ok(result) = remote_result_receiver.try_recv() {
            remote_in_flight = false;
            match result {
                Ok(result) => {
                    let mut retry_after = Duration::from_secs(result.backoff_seconds);
                    if recovery_required {
                        match engine.full_cycle() {
                            Ok(catch_up) => {
                                recovery_required = false;
                                next_remote_retry = None;
                                eprintln!(
                                    "resume/reconnect catch-up complete: remote_events={} local_changes={}",
                                    catch_up.remote_events, catch_up.local_changes
                                );
                            }
                            Err(error) => {
                                eprintln!("resume/reconnect catch-up failed: {error:#}");
                                retry_after = retry_after.max(REMOTE_RETRY_INTERVAL);
                                next_remote_retry = Some(Instant::now() + REMOTE_RETRY_INTERVAL);
                            }
                        }
                    } else if result.changes {
                        match engine.poll_remote() {
                            Ok(changes) if changes > 0 => {
                                next_remote_retry = None;
                                eprintln!("Dropbox event sync complete: changes={changes}")
                            }
                            Ok(_) => next_remote_retry = None,
                            Err(error) => {
                                eprintln!("Dropbox catch-up failed: {error:#}");
                                retry_after = retry_after.max(REMOTE_RETRY_INTERVAL);
                                next_remote_retry = Some(Instant::now() + REMOTE_RETRY_INTERVAL);
                            }
                        }
                    }
                    next_remote_request = Some(Instant::now() + retry_after);
                }
                Err(error) => {
                    eprintln!("Dropbox longpoll failed: {error:#}");
                    recovery_required = true;
                    next_remote_request = None;
                    next_remote_retry = Some(Instant::now() + REMOTE_RETRY_INTERVAL);
                }
            }
        }

        if next_remote_retry.is_some_and(|deadline| Instant::now() >= deadline) {
            let recovery = recovery_required;
            let result = if recovery {
                engine.full_cycle().map(|result| {
                    (result.remote_events, result.local_changes)
                })
            } else {
                engine.poll_remote().map(|changes| (changes, 0))
            };
            match result {
                Ok((remote_events, local_changes)) => {
                    if recovery {
                        recovery_required = false;
                    }
                    eprintln!(
                        "Dropbox retry sync complete: remote_events={remote_events} local_changes={local_changes}"
                    );
                    next_remote_retry = None;
                    if !remote_in_flight {
                        next_remote_request = Some(Instant::now());
                    }
                }
                Err(error) => {
                    eprintln!("Dropbox retry failed: {error:#}");
                    next_remote_retry = Some(Instant::now() + REMOTE_RETRY_INTERVAL);
                }
            }
        }

        if !remote_in_flight
            && next_remote_request.is_some_and(|deadline| Instant::now() >= deadline)
        {
            remote_request_sender.send(engine.cursor()?)?;
            remote_in_flight = true;
            next_remote_request = None;
        }
    }
    drop(watcher);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_excludes_read_access_events() {
        let event_kinds = watcher_config().event_kinds();
        assert_eq!(event_kinds, EventKindMask::CORE);
        assert!(!event_kinds.intersects(EventKindMask::ALL_ACCESS));
    }

    #[test]
    fn sleep_or_scheduler_gap_requires_delta_recovery() {
        let timeout = Duration::from_secs(1);
        assert!(!missed_runtime_interval(
            timeout,
            Duration::from_secs(1),
            Duration::from_secs(1)
        ));
        assert!(missed_runtime_interval(
            timeout,
            Duration::from_secs(1),
            Duration::from_secs(30)
        ));
        assert!(missed_runtime_interval(
            timeout,
            Duration::from_secs(30),
            Duration::from_secs(30)
        ));
    }
}
