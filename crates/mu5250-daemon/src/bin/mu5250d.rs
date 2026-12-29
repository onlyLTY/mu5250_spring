use anyhow::{Context, Result};
use mu5250_daemon::{http, ipc, Action, App, Mode};
use mu5250_proto::{ipc::SOCKET_PATH, AppConfig};
use mu5250_sys::{Device, Linux};
use std::{env, fs, path::PathBuf, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{signal, SignalKind},
};

#[cfg(all(target_os = "linux", target_env = "musl"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct SocketFile(PathBuf);
impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let mut path = PathBuf::from("/data/mu5250_spring/config.toml");
    let mut socket = PathBuf::from(SOCKET_PATH);
    let mut addr = "0.0.0.0:80".to_owned();
    let mut mode = Mode::Monitor;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if matches!(arg.as_str(), "-h" | "--help") {
            println!("mu5250d [--config <path>] [--socket <path>] [--http-addr <addr>] [--mode monitor|takeover]\n默认以 monitor 模式运行。");
            return Ok(());
        }
        let value = args.next().context("缺少参数值")?;
        match arg.as_str() {
            "--config" => path = value.into(),
            "--socket" => socket = value.into(),
            "--http-addr" => addr = value,
            "--mode" => {
                mode = match value.as_str() {
                    "monitor" => Mode::Monitor,
                    "takeover" => Mode::Takeover,
                    _ => anyhow::bail!("未知运行模式"),
                }
            }
            _ => anyhow::bail!("未知参数 {arg}"),
        }
    }
    let config = if path.try_exists()? {
        AppConfig::load(&path)?
    } else {
        AppConfig::default()
    };
    let app = App::new(mode, path, config)?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let tcp = TcpListener::bind(&addr).await.context("HTTP 监听失败")?;
    let unix = ipc::bind(&socket)?;
    let guard = SocketFile(socket);
    tracing::info!(
        "mu5250d {:?} HTTP {} IPC {}",
        mode,
        tcp.local_addr()?,
        guard.0.display()
    );
    let tasks = app.background();
    let mut uds = tokio::spawn(ipc::serve(unix, app.clone()));
    let mut web = tokio::spawn(http::serve(tcp, app.clone()));
    tokio::select! {
        _=term.recv()=>{},
        _=interrupt.recv()=>{},
        _=app.stopped()=>{},
        result=&mut uds=>if !app.stopping(){tracing::error!("IPC 已退出，{result:?}")},
        result=&mut web=>if !app.stopping(){tracing::error!("HTTP 已退出，{result:?}")},
    }
    app.request_exit(Action::Exit);
    let action = app.stopped().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        if !uds.is_finished() {
            let _ = (&mut uds).await;
        }
        if !web.is_finished() {
            let _ = (&mut web).await;
        }
    })
    .await;
    uds.abort();
    web.abort();
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    if action == Action::Shutdown {
        if let Err(e) = app.prepare_shutdown(mu5250_sys::power::Usb::read(&Linux).external()) {
            tracing::error!("保存关机充电标志失败，{e:#}");
        }
    }
    let result = app.cleanup(action).await;
    drop(guard);
    if let Err(e) = result {
        tracing::error!("退出时恢复充电失败，{e:#}")
    }
    match action {
        Action::Reboot => {
            Linux.run("/sbin/reboot", &[])?;
        }
        Action::Shutdown => {
            Linux.run("/sbin/poweroff", &[])?;
        }
        Action::Stock => {
            tracing::info!("已写入回退请求并释放接管资源")
        }
        Action::Exit => {}
    }
    Ok(())
}
