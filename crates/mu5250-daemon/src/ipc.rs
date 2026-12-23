use super::*;
use mu5250_proto::ipc::MAX_FRAME_BYTES;
use std::{
    collections::HashSet,
    io,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::Path,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

pub fn bind(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        ensure!(metadata.file_type().is_socket(), "指定路径不是套接字");
        match std::os::unix::net::UnixStream::connect(path) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path)?,
            _ => anyhow::bail!("已有守护进程监听该套接字"),
        }
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
pub async fn serve(listener: UnixListener, app: App) -> Result<()> {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _=app.stopped()=>break,
            accepted=listener.accept()=>{
                let (stream,_)=accepted?;
                let shared=app.clone();
                clients.spawn(async move{
                    if let Err(e)=client(stream,shared).await{tracing::debug!("IPC 连接已关闭，{e}")}
                });
            },
            _=clients.join_next(),if !clients.is_empty()=>{}
        }
    }
    let _ = time::timeout(Duration::from_secs(2), async {
        while clients.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}
async fn client(socket: UnixStream, app: App) -> Result<()> {
    let (reader, mut writer) = socket.into_split();
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut subscribed = false;
    let mut screen: Option<broadcast::Receiver<IpcEvent>> = None;
    let mut initial_screen = false;
    let mut events = app.events.subscribe();
    let mut telemetry = time::interval(Duration::from_secs(1));
    let mut jobs = JoinSet::new();
    let mut pending = HashSet::new();
    loop {
        // read_until 在 select 取消时保留已读字节，剩余预算须按本帧重新计算。
        let mut limited = (&mut reader).take((MAX_FRAME_BYTES + 1 - buf.len()) as u64);
        let message = tokio::select! {
            _=app.stopped(),if jobs.is_empty()=>break,
            response=jobs.join_next(),if !jobs.is_empty()=>{
                let (id,data)=response.unwrap()?;
                pending.remove(&id);
                IpcMessage::Response{id,data}
            }
            r=limited.read_until(b'\n',&mut buf),if !app.stopping()&&pending.len()<32=>{
                if r?==0&&buf.is_empty(){break}
                let decoded=IpcMessage::decode_line(&buf);
                let (id,data)=match decoded{
                    Ok(IpcMessage::Request{id,data})=>(id,data),
                    Err(mu5250_proto::ipc::IpcError::Invalid(_))=>{
                        let IpcMessage::Request{id,data}=serde_json::from_slice(&buf)? else{break};
                        (id,data)
                    },
                    _=>break
                };
                buf.clear();
                let reply=if let Err(e)=data.validate(){error(ErrorCode::InvalidRequest,e)}
                else if pending.contains(&id){error(ErrorCode::Busy,"请求编号重复")}
                else{match data{
                    IpcRequest::RegisterScreen=>{
                        screen=Some(app.screens.subscribe());
                        initial_screen=true;
                        IpcResponse::Ok
                    }
                    IpcRequest::Subscribe{interval_ms}=>{
                        events=app.events.subscribe();
                        telemetry=time::interval(Duration::from_millis(interval_ms.into()));
                        telemetry.set_missed_tick_behavior(MissedTickBehavior::Skip);
                        subscribed=true;
                        IpcResponse::Ok
                    }
                    IpcRequest::Unsubscribe=>{subscribed=false;IpcResponse::Ok}
                    req=>{
                        pending.insert(id);
                        let response=app.dispatch(id,req);
                        jobs.spawn(async move{(id,response.await)});
                        continue
                    }
                }};
                IpcMessage::Response{id,data:reply}
            }
            _=std::future::ready(()),if initial_screen=>{
                initial_screen=false;
                IpcMessage::Event{data:IpcEvent::ScreenControl{brightness_percent:Some(app.config().screen.brightness_percent),power_on:None}}
            }
            event=async {screen.as_mut().unwrap().recv().await},if screen.is_some()&&!initial_screen=>{
                let Ok(data)=event else{continue};
                IpcMessage::Event{data}
            }
            event=events.recv(),if subscribed=>{
                let Ok(data)=event else{continue};
                if screen.is_some() && matches!(data,IpcEvent::ScreenControl{..}) {continue;}
                IpcMessage::Event{data}
            }
            _=telemetry.tick(),if subscribed=>IpcMessage::Event{data:IpcEvent::Telemetry{snapshot:Box::new(app.status())}},
        };
        time::timeout(
            Duration::from_secs(5),
            writer.write_all(&message.encode_line()?),
        )
        .await??;
    }
    Ok(())
}

pub fn request(path: &Path, data: IpcRequest) -> Result<IpcResponse> {
    use std::io::Write;
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.write_all(&IpcMessage::Request { id: 1, data }.encode_line()?)?;
    let mut reader = io::BufReader::new(stream);
    while let Some(msg) = IpcMessage::read_from(&mut reader)? {
        if let IpcMessage::Response { id: 1, data } = msg {
            return Ok(data);
        }
    }
    anyhow::bail!("守护进程已关闭连接")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn monitor_rejects_power_commands_on_the_local_socket() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Monitor,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let path = dir.path().join("ipc.sock");
        let task = tokio::spawn(serve(bind(&path).unwrap(), app.clone()));
        tokio::task::spawn_blocking(move || {
            for command in [
                IpcRequest::SwapTypecPowerRole { to_source: true },
                IpcRequest::SetPowerbankEnabled { enabled: true },
                IpcRequest::SetUsbMode {
                    mode: UsbMode::Debug,
                },
            ] {
                assert!(matches!(
                    request(&path, command).unwrap(),
                    IpcResponse::Error {
                        code: ErrorCode::Unsupported,
                        ..
                    }
                ));
            }
        })
        .await
        .unwrap();
        app.request_exit(Action::Exit);
        task.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn local_wifi_credentials_and_history_survive_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        cfg.wifi.ssid = "家用热点".into();
        cfg.wifi.passphrase = Some("custom-key".into());
        let app = App::new(Mode::Monitor, dir.path().join("config.toml"), cfg).unwrap();
        let path = dir.path().join("ipc.sock");
        let task = tokio::spawn(serve(bind(&path).unwrap(), app.clone()));
        let date = traffic::today();
        for rx_bytes in [100, 133] {
            app.traffic.lock().await.sample(
                date,
                Some(net::Counters {
                    rx_bytes,
                    ..Default::default()
                }),
            );
        }
        let (creds, traffic) = tokio::task::spawn_blocking(move || {
            (
                request(&path, IpcRequest::GetWifiCredentials).unwrap(),
                request(&path, IpcRequest::GetTrafficHistory).unwrap(),
            )
        })
        .await
        .unwrap();
        assert!(matches!(creds, IpcResponse::WifiCredentials {
            ssid, passphrase: Some(key), enabled: true, band: WifiBand::Ghz5, channel: 149, bandwidth: WifiBandwidth::Eht80,
        } if ssid == "家用热点" && key == "custom-key"));
        assert!(
            matches!(traffic, IpcResponse::TrafficHistory { history } if history.total_rx_bytes == 33)
        );
        app.request_exit(Action::Exit);
        task.await.unwrap().unwrap();
        app.cleanup(Action::Exit).await.unwrap();
        let bytes = std::fs::read(dir.path().join("state/traffic_history.json")).unwrap();
        let history: mu5250_proto::telemetry::TrafficHistory =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(history.total_rx_bytes, 33);
    }

    #[tokio::test]
    async fn fragmented_request_unsubscribe_and_oversize() {
        let app = App::new(
            Mode::Monitor,
            Path::new("unused").into(),
            AppConfig::default(),
        )
        .unwrap();
        let (client_side, server) = UnixStream::pair().unwrap();
        let handler = tokio::spawn(client(server, app.clone()));
        let mut stream = BufReader::new(client_side);
        let mut line = Vec::new();
        let request = IpcMessage::Request {
            id: 9,
            data: IpcRequest::GetStatus,
        }
        .encode_line()
        .unwrap();
        stream.get_mut().write_all(&request[..10]).await.unwrap();
        tokio::task::yield_now().await;
        stream.get_mut().write_all(&request[10..]).await.unwrap();
        stream.read_until(b'\n', &mut line).await.unwrap();
        assert!(matches!(
            IpcMessage::decode_line(&line).unwrap(),
            IpcMessage::Response {
                id: 9,
                data: IpcResponse::Status { .. }
            }
        ));
        let mut subscribe = IpcMessage::Request {
            id: 10,
            data: IpcRequest::Subscribe { interval_ms: 1000 },
        }
        .encode_line()
        .unwrap();
        subscribe.extend(
            IpcMessage::Request {
                id: 11,
                data: IpcRequest::Unsubscribe,
            }
            .encode_line()
            .unwrap(),
        );
        stream.get_mut().write_all(&subscribe).await.unwrap();
        loop {
            line.clear();
            stream.read_until(b'\n', &mut line).await.unwrap();
            if matches!(
                IpcMessage::decode_line(&line).unwrap(),
                IpcMessage::Response {
                    id: 11,
                    data: IpcResponse::Ok
                }
            ) {
                break;
            }
        }
        app.emit(IpcEvent::SimSlotsChanged { slots: vec![] });
        stream
            .get_mut()
            .write_all(&vec![b'x'; MAX_FRAME_BYTES + 1])
            .await
            .unwrap();
        line.clear();
        assert_eq!(stream.read_until(b'\n', &mut line).await.unwrap(), 0);
        handler.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn concurrent_clients_events_and_frames() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Monitor,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let path = dir.path().join("ipc.sock");
        let handle = tokio::spawn(serve(bind(&path).unwrap(), app.clone()));
        let mut readers = vec![];
        for _ in 0..2 {
            let mut s = UnixStream::connect(&path).await.unwrap();
            s.write_all(
                &IpcMessage::Request {
                    id: 17,
                    data: IpcRequest::Subscribe { interval_ms: 1000 },
                }
                .encode_line()
                .unwrap(),
            )
            .await
            .unwrap();
            let mut reader = BufReader::new(s);
            let mut line = vec![];
            reader.read_until(b'\n', &mut line).await.unwrap();
            assert_eq!(
                IpcMessage::decode_line(&line).unwrap(),
                IpcMessage::Response {
                    id: 17,
                    data: IpcResponse::Ok
                }
            );
            readers.push(reader)
        }
        app.emit(IpcEvent::SimSlotsChanged { slots: vec![] });
        for mut reader in readers {
            let mut seen = [false; 2];
            for _ in 0..2 {
                let mut line = vec![];
                time::timeout(Duration::from_secs(2), reader.read_until(b'\n', &mut line))
                    .await
                    .unwrap()
                    .unwrap();
                match IpcMessage::decode_line(&line).unwrap() {
                    IpcMessage::Event {
                        data: IpcEvent::Telemetry { .. },
                    } => seen[0] = true,
                    IpcMessage::Event {
                        data: IpcEvent::SimSlotsChanged { .. },
                    } => seen[1] = true,
                    _ => panic!(),
                }
            }
            assert_eq!(seen, [true, true])
        }
        let response = tokio::task::spawn_blocking(move || request(&path, IpcRequest::GetStatus))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(response, IpcResponse::Status { .. }));
        app.request_exit(Action::Exit);
        handle.await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn registered_screen_survives_telemetry_unsubscribe() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Takeover,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let (stream, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(client(server, app.clone()));
        let mut reader = BufReader::new(stream);
        for (id, req) in [
            (1, IpcRequest::RegisterScreen),
            (2, IpcRequest::Unsubscribe),
        ] {
            reader
                .get_mut()
                .write_all(&IpcMessage::Request { id, data: req }.encode_line().unwrap())
                .await
                .unwrap();
        }
        let mut read = async || {
            let mut line = vec![];
            time::timeout(Duration::from_secs(1), reader.read_until(b'\n', &mut line))
                .await
                .unwrap()
                .unwrap();
            IpcMessage::decode_line(&line).unwrap()
        };
        let mut initial = false;
        for _ in 0..3 {
            if let IpcMessage::Event {
                data:
                    IpcEvent::ScreenControl {
                        brightness_percent: Some(p),
                        ..
                    },
            } = read().await
            {
                assert_eq!(p, app.config().screen.brightness_percent);
                initial = true;
            }
        }
        assert!(initial);
        for on in [false, true] {
            assert_eq!(
                app.dispatch(3, IpcRequest::SetScreenPower { on }).await,
                IpcResponse::Ok
            );
            assert_eq!(
                read().await,
                IpcMessage::Event {
                    data: IpcEvent::ScreenControl {
                        brightness_percent: None,
                        power_on: Some(on)
                    }
                }
            );
        }
        drop(reader);
        task.await.unwrap().unwrap();
        assert_eq!(app.screens.receiver_count(), 0);
    }

    #[tokio::test]
    async fn ipc_eof_does_not_cancel_an_accepted_change() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new(
            Mode::Takeover,
            dir.path().join("config.toml"),
            AppConfig::default(),
        )
        .unwrap();
        let mut screen = app.screens.subscribe();
        let (mut stream, server) = UnixStream::pair().unwrap();
        let guard = app.state.lock().await;
        let task = tokio::spawn(client(server, app.clone()));
        let request = IpcMessage::Request {
            id: 1,
            data: IpcRequest::SetBrightness { percent: 38 },
        };
        stream
            .write_all(&request.encode_line().unwrap())
            .await
            .unwrap();
        drop(stream);
        task.await.unwrap().unwrap();
        drop(guard);
        let event = time::timeout(Duration::from_secs(2), screen.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event,
            IpcEvent::ScreenControl {
                brightness_percent: Some(38),
                power_on: None
            }
        );
        let _guard = app.state.lock().await;
        assert_eq!(
            AppConfig::load(&app.path)
                .unwrap()
                .screen
                .brightness_percent,
            38
        );
    }
}
