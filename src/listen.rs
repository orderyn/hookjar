//! `hookjar listen`: puts the parts together and runs them.

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::watch;

use crate::cleaner::{Cleaner, Keep};
use crate::cli::ListenArgs;
use crate::db::{self, ServerLock};
use crate::dispatcher::{self, Dispatcher};
use crate::forwarder::{self, Forwarder};
use crate::reader::Reader;
use crate::receiver;
use crate::writer::Writer;

/// An app that takes longer to accept a connection is down, not slow.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub fn run(args: ListenArgs) -> Result<()> {
    return_large_memory();
    let path = args.db.path()?;
    let _lock = ServerLock::acquire(&path)?;
    let instance = forwarder::new_instance();
    let target = args.forward.clone();
    let forwarder = Forwarder::new(args.forward, &instance, CONNECT_TIMEOUT, args.timeout)?;

    let (writer, writer_thread) = Writer::start(db::open(&path)?);
    let dispatcher = Dispatcher::new(
        Reader::new(db::open_to_read(&path)?),
        writer.clone(),
        forwarder,
        dispatcher::Settings::new(args.concurrency.into(), args.max_attempts),
    );
    let keep = Keep {
        delivered: args.keep,
        failed: args.keep_failed,
    };
    let cleaner = Cleaner::new(path.clone(), writer.clone(), keep);
    let settings = receiver::Settings::new(args.priority, instance, args.max_body);

    let runtime = Runtime::new().context("can't start")?;
    let result = runtime.block_on(async {
        let listener = TcpListener::bind((args.bind, args.port))
            .await
            .with_context(|| format!("can't listen on {}:{}", args.bind, args.port))?;
        let signal = stop_signal()?;

        tracing::info!("saving webhooks in {}", path.display());
        tracing::info!("delivering them to {target}");
        if !target.has_path() {
            tracing::warn!(
                "--forward has no path, so strangers can reach every page of your app. \
                 Better use one, such as {target}webhooks"
            );
        }
        tracing::info!("listening on http://{}", listener.local_addr()?);

        // All parts stop together.
        let (stop, stopped) = watch::channel(false);
        let stopped = || {
            let mut stopped = stopped.clone();
            async move { _ = stopped.wait_for(|&stopped| stopped).await }
        };
        tokio::try_join!(
            async {
                signal.await;
                stop.send_replace(true);
                Ok(())
            },
            async {
                dispatcher.run(stopped()).await;
                Ok(())
            },
            async {
                cleaner.run(stopped()).await;
                Ok(())
            },
            receiver::serve(listener, writer, settings, stopped()),
        )?;
        Ok(())
    });

    // Ends what is left, so that the writer can finish and stop. The time limit
    // is for looking up the app's name, which can't be interrupted.
    runtime.shutdown_timeout(Duration::from_secs(1));
    writer_thread
        .join()
        .map_err(|_| anyhow!("the database writer crashed"))?;
    if result.is_ok() {
        tracing::info!("stopped");
    }
    result
}

/// Gives the memory of large webhooks back to the system as soon as they are done.
/// Without this, glibc keeps much of it in case it is needed again. In a flood of
/// 25 MiB webhooks, hookjar took three times as much.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
fn return_large_memory() {
    const MIB: libc::c_int = 1024 * 1024;
    // SAFETY: this only changes a setting, and no other thread is running yet.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, MIB) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn return_large_memory() {}

/// Ready to use when this returns, so a signal right after start isn't missed.
#[cfg(unix)]
fn stop_signal() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        tracing::info!("stopping");
    })
}

#[cfg(not(unix))]
fn stop_signal() -> Result<impl Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        interrupt.recv().await;
        tracing::info!("stopping");
    })
}
