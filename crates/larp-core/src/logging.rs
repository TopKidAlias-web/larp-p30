//! One tracing setup for every binary.
//!
//! Filter with `LARP_LOG` (falls back to `RUST_LOG`), e.g.
//! `LARP_LOG=larp_loader=trace,info`. A plain release build logs info
//! and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! # Levels
//!
//! - `error`: something failed and has consequences the layer cannot
//!   cover (the device is removed, a call with no fallback fails).
//! - `warn`: something went wrong or is not supported and the layer fell
//!   back in a way that may show (a feature refused, a file missing, a view
//!   left null). Once per kind, with a count if it repeats; never for an
//!   expected event.
//! - `info`, what a release build shows: what is running (build, console,
//!   title, device, the settings and switches in effect, the upscaler),
//!   milestones (the world is running, the title exited), and the periodic
//!   frame line with the presents' timing. A few dozen lines at the start,
//!   then a few lines each report.
//! - `debug`, what a diagnostics build shows: the periodic reports of
//!   counters, once-per-kind notes, the debugging switches' states, and
//!   events that come at most a few hundred times a run.
//! - `trace`: one line per object, call or frame beyond that; shown only
//!   when `LARP_LOG` asks for it.
//!
//! # Form
//!
//! - A message starts with its subject and a colon (`copy queue: ...`,
//!   `pipelines: ...`): the thing it is about, in plain words, not the
//!   module, which the target already names.
//! - Then what happened, in plain words. A report says what it counts and
//!   over what (`per frame`, `since the last line`).
//! - Every number has a label and a unit (`sent 12.3 MB/frame`,
//!   `waited 0.4 ms`); identifiers are fields (`hash=...`).
//! - No history and no commentary: no "as before", run names, or why the
//!   code is as it is. That is for comments.
//! - A count that shows a wrong premise when it is not 0 says `expected 0`.
//! - A long report continues on lines indented two spaces; no line much
//!   past 200 characters.
//!
//! # Writing
//!
//! A line is written by a thread of its own (`LARP_LOG_ASYNC`, on unless
//! `0`), not by the thread that logs it: a write to the log file can wait
//! for the disk (a cache flush through the volume's filters took 67-115 ms
//! in run L23), and the present thread logs the periodic report and the
//! spike lines. The logging thread only queues the line. An error line
//! waits until it and every line before it are written (up to
//! [`ERROR_WAIT`]), as the process may end right after one. A full queue
//! drops lines rather than wait, and says how many when it has room again.
//! [`flush_and_write_directly`] empties the queue and has every later line
//! written by the thread that logs it, for a process that is ending.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::OnceLock;
use std::time::Duration;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `LARP_LOG`: info, and in a diagnostics build the
/// debug lines of the layer's own crates (every target starting `larp`).
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,larp=debug"
} else {
    "info"
};

/// Lines the queue holds before new ones are dropped.
const QUEUE_LINES: usize = 8192;
/// How long an error line, or [`flush_and_write_directly`], waits for the
/// queue to be written.
pub const ERROR_WAIT: Duration = Duration::from_secs(2);

enum Message {
    Line(Vec<u8>),
    /// Answered once every line before it is written.
    Flush(SyncSender<()>),
}

/// The queue to the writing thread, when `LARP_LOG_ASYNC` is on.
static QUEUE: OnceLock<SyncSender<Message>> = OnceLock::new();
/// Set once lines are written by the thread that logs them again.
static DIRECT: AtomicBool = AtomicBool::new(false);
/// Lines dropped as the queue was full, not yet reported.
static DROPPED: AtomicU64 = AtomicU64::new(0);

fn async_on() -> bool {
    std::env::var("LARP_LOG_ASYNC").map_or(true, |v| v.trim() != "0")
}

/// Writes every queued line to `out`, batch by batch, until the queue
/// closes.
fn write_lines(rx: &Receiver<Message>, out: &mut dyn FnMut(&[u8])) {
    while let Ok(first) = rx.recv() {
        let mut batch = Vec::new();
        let mut answers = Vec::new();
        let mut take = |m: Message, batch: &mut Vec<u8>| match m {
            Message::Line(l) => batch.extend_from_slice(&l),
            Message::Flush(a) => answers.push(a),
        };
        take(first, &mut batch);
        while let Ok(m) = rx.try_recv() {
            take(m, &mut batch);
        }
        if !batch.is_empty() {
            out(&batch);
        }
        for a in answers {
            let _ = a.try_send(());
        }
    }
}

fn start_writer() -> SyncSender<Message> {
    let (tx, rx) = sync_channel(QUEUE_LINES);
    let started = std::thread::Builder::new()
        .name("larp-log".into())
        .spawn(move || {
            write_lines(&rx, &mut |bytes| {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(bytes);
                let _ = err.flush();
            })
        });
    if started.is_err() {
        DIRECT.store(true, Ordering::SeqCst);
    }
    tx
}

/// Waits until every line queued so far is written, up to `wait`.
fn flush_queue(tx: &SyncSender<Message>, wait: Duration) {
    let (atx, arx) = sync_channel(1);
    if tx.send(Message::Flush(atx)).is_ok() {
        let _ = arx.recv_timeout(wait);
    }
}

/// Writes every queued line (up to [`ERROR_WAIT`]), then has every later
/// line written by the thread that logs it. For a process that is ending:
/// its threads, the writing one too, may be ended.
pub fn flush_and_write_directly() {
    if let Some(tx) = QUEUE.get() {
        flush_queue(tx, ERROR_WAIT);
    }
    DIRECT.store(true, Ordering::SeqCst);
}

/// One line, sent to the queue as a whole when the formatter is done.
pub struct Line {
    bytes: Vec<u8>,
    error: bool,
}

impl Write for Line {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_direct(bytes: &[u8]) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(bytes);
}

impl Drop for Line {
    fn drop(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        if bytes.is_empty() {
            return;
        }
        let tx = match QUEUE.get() {
            Some(tx) if !DIRECT.load(Ordering::Relaxed) => tx,
            _ => return write_direct(&bytes),
        };
        let dropped = DROPPED.load(Ordering::Relaxed);
        if dropped > 0 {
            let note = format!("log: {dropped} lines dropped, the queue to the log file was full\n");
            if tx.try_send(Message::Line(note.into_bytes())).is_ok() {
                DROPPED.fetch_sub(dropped, Ordering::Relaxed);
            }
        }
        match tx.try_send(Message::Line(bytes)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(Message::Line(b))) => write_direct(&b),
            Err(TrySendError::Disconnected(_)) => {}
        }
        if self.error {
            flush_queue(tx, ERROR_WAIT);
        }
    }
}

/// Makes a [`Line`] per event when `LARP_LOG_ASYNC` is on.
struct Writer;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Writer {
    type Writer = Line;
    fn make_writer(&'a self) -> Line {
        Line { bytes: Vec::new(), error: false }
    }
    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Line {
        Line { bytes: Vec::new(), error: *meta.level() == tracing::Level::ERROR }
    }
}

/// Serialises tests that set `LARP_LOG_ASYNC`.
#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn init() {
    let filter = std::env::var("LARP_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT));
    let layer = tracing_subscriber::fmt::layer().with_target(true);
    if async_on() {
        let _ = QUEUE.set(start_writer());
        let _ = tracing_subscriber::registry()
            .with(CAP)
            .with(filter)
            .with(layer.with_writer(Writer))
            .try_init();
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            flush_and_write_directly();
            hook(info);
        }));
    } else {
        let _ = tracing_subscriber::registry()
            .with(CAP)
            .with(filter)
            .with(layer.with_writer(std::io::stderr))
            .try_init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_every_line_in_order_and_answers_flushes_after_them() {
        let (tx, rx) = sync_channel(16);
        for i in 0..5 {
            tx.send(Message::Line(format!("{i}\n").into_bytes())).unwrap();
        }
        let (atx, arx) = sync_channel(1);
        tx.send(Message::Flush(atx)).unwrap();
        tx.send(Message::Line(b"5\n".to_vec())).unwrap();
        drop(tx);
        let mut out = Vec::new();
        let mut answered_before_write = false;
        write_lines(&rx, &mut |b| {
            answered_before_write |= arx.try_recv().is_ok();
            out.extend_from_slice(b);
        });
        assert_eq!(out, b"0\n1\n2\n3\n4\n5\n");
        // Answered, and only once the lines before it were written.
        assert!(!answered_before_write);
        assert!(arx.try_recv().is_ok());
    }

    #[test]
    fn events_reach_the_writing_thread_whole_and_an_error_waits_for_it() {
        use std::sync::{Arc, Mutex};
        let (tx, rx) = sync_channel(QUEUE_LINES);
        assert!(QUEUE.set(tx).is_ok(), "only this test sets the queue");
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&out);
        std::thread::spawn(move || {
            write_lines(&rx, &mut |b| {
                std::thread::sleep(Duration::from_millis(20));
                sink.lock().unwrap().extend_from_slice(b);
            })
        });
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(Writer)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("first line");
            tracing::info!("second line");
            tracing::error!("an error");
        });
        // The error line returned only once it and the lines before it were
        // written (the writer sleeps 20 ms a batch).
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].ends_with("first line"));
        assert!(lines[1].ends_with("second line"));
        assert!(lines[2].contains("ERROR") && lines[2].ends_with("an error"));
    }

    #[test]
    fn a_full_queue_drops_rather_than_waits() {
        let (tx, _rx) = sync_channel::<Message>(1);
        tx.try_send(Message::Line(b"a".to_vec())).unwrap();
        assert!(matches!(
            tx.try_send(Message::Line(b"b".to_vec())),
            Err(TrySendError::Full(_))
        ));
    }

    #[test]
    fn off_value_is_zero() {
        let _g = TEST_LOCK.lock().unwrap();
        // SAFETY: tests touching this variable hold TEST_LOCK.
        unsafe { std::env::set_var("LARP_LOG_ASYNC", "0") };
        assert!(!async_on());
        unsafe { std::env::set_var("LARP_LOG_ASYNC", "1") };
        assert!(async_on());
        unsafe { std::env::remove_var("LARP_LOG_ASYNC") };
        assert!(async_on());
    }
}
