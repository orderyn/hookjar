//! `hookjar listen`: puts the parts together and runs them.

use anyhow::{Context, Result, anyhow};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

use crate::cli::ListenArgs;
use crate::db::{self, ServerLock};
use crate::receiver::{self, Limits};
use crate::writer::Writer;

pub fn run(args: ListenArgs) -> Result<()> {
    let path = match args.db {
        Some(path) => path,
        None => db::default_path()?,
    };
    let _lock = ServerLock::acquire(&path)?;
    let (writer, writer_thread) = Writer::start(db::open(&path)?);

    let runtime = Runtime::new().context("can't start")?;
    let result = runtime.block_on(async {
        let listener = TcpListener::bind((args.bind, args.port))
            .await
            .with_context(|| format!("can't listen on {}:{}", args.bind, args.port))?;
        let stop = stop_signal()?;

        tracing::info!("saving webhooks in {}", path.display());
        tracing::warn!("webhooks are only saved for now. Delivery isn't built yet");
        tracing::info!("listening on http://{}", listener.local_addr()?);

        receiver::serve(listener, writer, Limits::new(args.max_body), stop).await
    });

    // Ends leftover requests, so the writer can finish what it has and stop.
    drop(runtime);
    writer_thread
        .join()
        .map_err(|_| anyhow!("the database writer crashed"))?;
    if result.is_ok() {
        tracing::info!("stopped");
    }
    result
}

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
