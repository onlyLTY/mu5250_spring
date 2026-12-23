//! A single background socket owner. UI commands are scoped to a connection:
//! never replay a stale power or SIM operation after a reconnect.
use mu5250_proto::{
    esim::SimSlot,
    ipc::{IpcEvent, IpcMessage, IpcRequest, IpcResponse, MAX_FRAME_BYTES},
};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Update {
    Connected(bool),
    Event(IpcEvent),
    Reply(IpcRequest, IpcResponse),
}

pub fn initial_requests(slot: SimSlot) -> [IpcRequest; 5] {
    use IpcRequest::*;
    [
        Subscribe { interval_ms: 1000 },
        GetStatus,
        ListSimSlots,
        ListEsimProfiles { slot },
        ListSms { slot },
    ]
}

// A byte on the nonblocking socket wakes poll(2), the channel owns the data.
// A full socket already signals readiness, so wakeups may coalesce.
struct Sender<T>(mpsc::Sender<T>, UnixStream);
struct Mailbox<T>(mpsc::Receiver<T>, UnixStream);

fn channel<T>() -> io::Result<(Sender<T>, Mailbox<T>)> {
    let (tx, rx) = mpsc::channel();
    let (a, b) = UnixStream::pair()?;
    a.set_nonblocking(true)?;
    b.set_nonblocking(true)?;
    Ok((Sender(tx, a), Mailbox(rx, b)))
}

impl<T> Sender<T> {
    fn send(&self, msg: T) -> anyhow::Result<()> {
        self.0
            .send(msg)
            .map_err(|_| anyhow::anyhow!("channel closed"))?;
        loop {
            match (&self.1).write(&[1]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e.into()),
                _ => return Ok(()),
            }
        }
    }
}

impl<T> Mailbox<T> {
    fn drain(&self) -> mpsc::TryIter<'_, T> {
        let mut buffer = [0; 128];
        while let Ok(1..) = (&self.1).read(&mut buffer) {}
        self.0.try_iter()
    }
}

pub struct Client {
    commands: Sender<Option<IpcRequest>>,
    updates: Mailbox<Update>,
}

impl Client {
    pub fn connect(path: PathBuf) -> io::Result<Self> {
        let (commands, rx) = channel()?;
        let (tx, updates) = channel()?;
        thread::Builder::new()
            .name("mu5250-ipc".into())
            .spawn(move || worker(path, rx, tx))?;
        Ok(Self { commands, updates })
    }

    pub fn fd(&self) -> RawFd {
        self.updates.1.as_raw_fd()
    }
    pub fn request(&self, request: IpcRequest) -> anyhow::Result<()> {
        request.validate()?;
        self.commands.send(Some(request))
    }
    pub fn drain(&self) -> impl Iterator<Item = Update> + '_ {
        self.updates.drain()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.commands.send(None);
    }
}

fn worker(path: PathBuf, commands: Mailbox<Option<IpcRequest>>, updates: Sender<Update>) {
    let min = Duration::from_millis(125);
    let mut delay = min;
    loop {
        if let Ok(socket) = UnixStream::connect(&path) {
            let start = Instant::now();
            let mut session = Session::new(socket);
            match session.run(&commands, &updates) {
                Ok(()) => return,
                Err(error) => eprintln!("IPC: {error}"),
            }
            if updates.send(Update::Connected(false)).is_err() {
                return;
            }
            if start.elapsed() >= Duration::from_secs(1) {
                delay = min;
            }
        }
        let until = Instant::now() + delay;
        loop {
            if crate::wait_readable(
                &[commands.1.as_raw_fd()],
                Some(until.saturating_duration_since(Instant::now())),
            )
            .is_err()
            {
                return;
            }
            // Drop requests queued against the disconnected session.
            if commands.drain().any(|v| v.is_none()) {
                return;
            }
            if Instant::now() >= until {
                break;
            }
        }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

struct Session {
    socket: UnixStream,
    id: u64,
    pending: HashMap<u64, (IpcRequest, Instant)>,
    partial: Vec<u8>,
}

impl Session {
    fn new(socket: UnixStream) -> Self {
        Self {
            socket,
            id: 0,
            pending: HashMap::new(),
            partial: vec![],
        }
    }

    fn send(&mut self, data: IpcRequest) -> anyhow::Result<()> {
        self.id += 1;
        let request = IpcMessage::Request {
            id: self.id,
            data: data.clone(),
        };
        self.socket.write_all(&request.encode_line()?)?;
        self.pending
            .insert(self.id, (data, Instant::now() + Duration::from_secs(30)));
        Ok(())
    }

    fn run(
        &mut self,
        commands: &Mailbox<Option<IpcRequest>>,
        updates: &Sender<Update>,
    ) -> anyhow::Result<()> {
        self.socket
            .set_write_timeout(Some(Duration::from_secs(2)))?;
        self.send(IpcRequest::RegisterScreen)?;
        for request in initial_requests(SimSlot::default()) {
            self.send(request)?;
        }
        updates.send(Update::Connected(true))?;
        loop {
            let timeout = self
                .pending
                .values()
                .map(|(_, t)| *t)
                .min()
                .map(|t| t.saturating_duration_since(Instant::now()));
            anyhow::ensure!(timeout != Some(Duration::ZERO), "request timed out");
            let ready =
                crate::wait_readable(&[self.socket.as_raw_fd(), commands.1.as_raw_fd()], timeout)?;
            if ready[0] {
                let mut buf = [0; 8192];
                let count = self.socket.read(&mut buf)?;
                anyhow::ensure!(count != 0, "disconnected");
                for chunk in buf[..count].split_inclusive(|b| *b == b'\n') {
                    anyhow::ensure!(
                        self.partial.len() + chunk.len() <= MAX_FRAME_BYTES,
                        "frame too large"
                    );
                    self.partial.extend_from_slice(chunk);
                    if chunk.ends_with(b"\n") {
                        let message = IpcMessage::decode_line(&self.partial)?;
                        self.partial.clear();
                        match message {
                            IpcMessage::Response { id, data } => {
                                if let Some((req, _)) = self.pending.remove(&id) {
                                    updates.send(Update::Reply(req, data))?;
                                }
                            }
                            IpcMessage::Event { data } => updates.send(Update::Event(data))?,
                            IpcMessage::Request { .. } => {
                                anyhow::bail!("unexpected server request")
                            }
                        }
                    }
                }
            }
            if ready[1] {
                for command in commands.drain() {
                    let Some(req) = command else { return Ok(()) };
                    self.send(req)?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;

    #[test]
    fn subscription_fragmented_events_commands_and_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sock");
        let server = UnixListener::bind(&path).unwrap();
        let client = Client::connect(path).unwrap();
        let wait =
            |fd| assert!(crate::wait_readable(&[fd], Some(Duration::from_secs(3))).unwrap()[0]);
        let connect = || {
            wait(server.as_raw_fd());
            let socket = server.accept().unwrap().0;
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let slot = SimSlot::Slot1;
            use IpcRequest::*;
            for (i, req) in [
                RegisterScreen,
                Subscribe { interval_ms: 1000 },
                GetStatus,
                ListSimSlots,
                ListEsimProfiles { slot },
                ListSms { slot },
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(
                    IpcMessage::read_from(&mut reader).unwrap(),
                    Some(IpcMessage::Request {
                        id: i as u64 + 1,
                        data: req
                    })
                );
            }
            reader
        };
        let mut stream = connect();
        let event = IpcMessage::Event {
            data: IpcEvent::Telemetry {
                snapshot: Box::default(),
            },
        }
        .encode_line()
        .unwrap();
        stream.get_mut().write_all(&event[..5]).unwrap();
        client.request(IpcRequest::Redial).unwrap();
        assert_eq!(
            IpcMessage::read_from(&mut stream).unwrap(),
            Some(IpcMessage::Request {
                id: 7,
                data: IpcRequest::Redial
            })
        );
        stream.get_mut().write_all(&event[5..]).unwrap();
        stream
            .get_mut()
            .write_all(
                &IpcMessage::Response {
                    id: 7,
                    data: IpcResponse::Ok,
                }
                .encode_line()
                .unwrap(),
            )
            .unwrap();
        let mut updates = vec![];
        while updates.len() < 3 {
            wait(client.fd());
            updates.extend(client.drain());
        }
        assert!(matches!(
            &updates[..],
            [
                Update::Connected(true),
                Update::Event(IpcEvent::Telemetry { .. }),
                Update::Reply(IpcRequest::Redial, IpcResponse::Ok)
            ]
        ));
        drop(stream);
        let _new = connect();
        while updates.len() < 5 {
            wait(client.fd());
            updates.extend(client.drain());
        }
        assert!(matches!(
            &updates[3..],
            [Update::Connected(false), Update::Connected(true)]
        ));
    }
}
