//! Atividade dos aplicativos (experimental, desligado por padrão).
//!
//! Apps e jogos com "Rich Presence" mandam a atividade para o Discord por um canal local
//! (`discord-ipc-0`). Com o Discord fechado, o Waiting Room atende esse canal no lugar dele.
//! Nada passa por conta do Discord; só o nome e o ícone do app são consultados na API pública
//! dele (com o `curl` do sistema).

use crate::proto::{Activity, MAX_ACTIVITY_ICON};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

const NAP: Duration = Duration::from_millis(200);
const MAX_PACKET: usize = 64 * 1024;
const MAX_APPS: usize = 8;

type Callback = dyn Fn(Result<Activity, String>) + Send + Sync;

struct Server {
    stop: AtomicBool,
    clients: AtomicUsize,
    /// atividade de cada conexão; a mais recente fica no fim
    active: Mutex<Vec<(u64, Activity)>>,
    /// client_id -> (nome, ícone)
    apps: Mutex<HashMap<String, (String, Vec<u8>)>>,
    on_change: Box<Callback>,
}

impl Server {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn set(&self, conn: u64, a: Option<Activity>) {
        let mut list = self.active.lock().unwrap();
        list.retain(|(c, _)| *c != conn);
        list.extend(a.map(|a| (conn, a)));
        if !self.stopped() {
            (self.on_change)(Ok(list.last().map(|(_, a)| a.clone()).unwrap_or_default()));
        }
    }

    /// Nome e ícone do app. Só guarda em cache o que deu certo.
    fn app(&self, id: &str) -> (String, Vec<u8>) {
        if let Some(a) = self.apps.lock().unwrap().get(id) {
            return a.clone();
        }
        if id.is_empty() || id.len() > 24 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Default::default();
        }
        let info = ["applications", "oauth2/applications"].iter().find_map(|p| {
            let body = fetch(&format!("https://discord.com/api/v10/{p}/{id}/rpc"), 256 * 1024)?;
            let v: Value = serde_json::from_slice(&body).ok()?;
            let name = v["name"].as_str()?.to_string();
            Some((name, v["icon"].as_str().unwrap_or("").to_string()))
        });
        let Some((name, hash)) = info else { return Default::default() };
        let icon = if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            load_icon(&format!("https://cdn.discordapp.com/app-icons/{id}/{hash}.png?size=64"))
        } else {
            vec![]
        };
        self.apps.lock().unwrap().insert(id.to_string(), (name.clone(), icon.clone()));
        (name, icon)
    }
}

/// Soltar encerra o atendimento.
pub struct Watcher {
    server: Arc<Server>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.server.stop.store(true, Ordering::Relaxed);
        ipc::wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `on_change` recebe a atividade (vazia = nenhuma) ou o motivo de não funcionar.
pub fn watch(on_change: impl Fn(Result<Activity, String>) + Send + Sync + 'static) -> Watcher {
    let server = Arc::new(Server {
        stop: AtomicBool::new(false),
        clients: AtomicUsize::new(0),
        active: Default::default(),
        apps: Default::default(),
        on_change: Box::new(on_change),
    });
    let s = server.clone();
    let thread = thread::spawn(move || {
        let mut reported = false;
        let mut next = 0u64;
        while !s.stopped() {
            match ipc::Listener::bind() {
                Ok(mut l) => {
                    reported = false;
                    (s.on_change)(Ok(Activity::default()));
                    while !s.stopped() {
                        match l.accept() {
                            Ok(Some(conn)) => {
                                if s.stopped() || s.clients.load(Ordering::Relaxed) >= MAX_APPS {
                                    continue;
                                }
                                s.clients.fetch_add(1, Ordering::Relaxed);
                                next += 1;
                                let (s, id) = (s.clone(), next);
                                thread::spawn(move || {
                                    let _ = serve(&s, conn, id);
                                    s.set(id, None);
                                    s.clients.fetch_sub(1, Ordering::Relaxed);
                                });
                            }
                            Ok(None) => thread::sleep(NAP),
                            Err(_) => break,
                        }
                    }
                }
                Err(e) => {
                    if !reported {
                        (s.on_change)(Err(e));
                        reported = true;
                    }
                }
            }
            // ocupado (Discord aberto): tenta de novo em 5 s
            for _ in 0..25 {
                if s.stopped() {
                    break;
                }
                thread::sleep(NAP);
            }
        }
    });
    Watcher { server, thread: Some(thread) }
}

fn read_full(s: &Server, r: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    let mut n = 0;
    while n < buf.len() {
        if s.stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match r.read(&mut buf[n..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(k) => n += k,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                thread::sleep(NAP)
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn send(w: &mut impl Write, op: u32, body: &Value) -> io::Result<()> {
    let body = body.to_string().into_bytes();
    let mut p = Vec::with_capacity(8 + body.len());
    p.extend_from_slice(&op.to_le_bytes());
    p.extend_from_slice(&(body.len() as u32).to_le_bytes());
    p.extend(body);
    w.write_all(&p)
}

/// Protocolo do IPC: `[op u32][tamanho u32][json]`. 0 = handshake, 1 = quadro, 2 = fechar, 3/4 = ping/pong.
fn serve(s: &Server, mut conn: ipc::Conn, id: u64) -> io::Result<()> {
    let mut client_id = String::new();
    loop {
        let mut head = [0u8; 8];
        read_full(s, &mut conn, &mut head)?;
        let op = u32::from_le_bytes(head[..4].try_into().unwrap());
        let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
        if len > MAX_PACKET {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; len];
        read_full(s, &mut conn, &mut body)?;
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        match op {
            0 => {
                client_id = v["client_id"].as_str().unwrap_or("").to_string();
                send(&mut conn, 1, &json!({
                    "cmd": "DISPATCH", "evt": "READY", "nonce": null,
                    "data": {
                        "v": 1,
                        "config": { "cdn_host": "cdn.discordapp.com", "api_endpoint": "//discord.com/api", "environment": "production" },
                        "user": { "id": "1", "username": "waiting-room", "discriminator": "0", "global_name": "Waiting Room", "avatar": null, "bot": false, "flags": 0, "premium_type": 0 }
                    }
                }))?;
            }
            1 => {
                let cmd = v["cmd"].as_str().unwrap_or("");
                let activity = &v["args"]["activity"];
                send(&mut conn, 1, &json!({ "cmd": cmd, "evt": null, "nonce": v["nonce"], "data": activity }))?;
                if cmd != "SET_ACTIVITY" {
                    continue;
                }
                if activity.is_null() {
                    s.set(id, None);
                    continue;
                }
                let (app_name, icon) = s.app(&client_id);
                let name = activity["name"].as_str().map(str::to_string).unwrap_or(app_name);
                if name.is_empty() {
                    (s.on_change)(Err("Um app mandou atividade, mas não consegui descobrir o nome dele.".into()));
                } else {
                    let detail = ["details", "state"]
                        .iter()
                        .filter_map(|k| activity[*k].as_str())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let time = &activity["timestamps"];
                    let (start, end) = (seconds(&time["start"]), seconds(&time["end"]));
                    s.set(id, Some(Activity { name, icon, detail, start, end }.sanitized()));
                }
            }
            2 => return Ok(()),
            3 => send(&mut conn, 4, &v)?,
            _ => {}
        }
    }
}

/// Os apps mandam o horário em segundos ou em milissegundos.
fn seconds(v: &Value) -> i32 {
    let t = v.as_f64().unwrap_or(0.0);
    (if t > 1e11 { t / 1000.0 } else { t }) as i32
}

fn fetch(url: &str, max: usize) -> Option<Vec<u8>> {
    let mut c = Command::new("curl");
    c.args(["-sSf", "--proto", "=https", "--max-time", "8", "--max-filesize", &max.to_string(), "--", url]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // sem janela de console
    }
    let out = c.output().ok()?;
    (out.status.success() && out.stdout.len() <= max).then_some(out.stdout)
}

/// Baixa e reduz para 32x32 (PNG), pequeno o bastante para mandar à sala.
fn load_icon(url: &str) -> Vec<u8> {
    let Some(bytes) = fetch(url, 2 * 1024 * 1024) else { return vec![] };
    let Some(px) = crate::img::decode_fit(&bytes, 32, 32) else { return vec![] };
    let mut out = io::Cursor::new(Vec::new());
    let ok = image::write_buffer_with_format(
        &mut out,
        px.as_bytes(),
        32,
        32,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .is_ok();
    let out = out.into_inner();
    if ok && out.len() <= MAX_ACTIVITY_ICON { out } else { vec![] }
}

const BUSY: &str = "O canal está em uso (Discord aberto?). Feche o Discord; tento de novo sozinho.";

#[cfg(unix)]
mod ipc {
    use super::BUSY;
    use std::{
        io,
        os::unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
        path::PathBuf,
        time::Duration,
    };

    pub type Conn = UnixStream;

    fn path() -> PathBuf {
        let dir = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
            .iter()
            .find_map(|v| std::env::var_os(v).filter(|s| !s.is_empty()));
        PathBuf::from(dir.unwrap_or_else(|| "/tmp".into())).join("discord-ipc-0")
    }

    pub struct Listener(UnixListener, PathBuf);

    impl Listener {
        pub fn bind() -> Result<Listener, String> {
            let p = path();
            if UnixStream::connect(&p).is_ok() {
                return Err(BUSY.into());
            }
            let _ = std::fs::remove_file(&p); // sobra de um app que fechou
            let l = UnixListener::bind(&p).map_err(|e| format!("Não consegui abrir o canal: {e}"))?;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            l.set_nonblocking(true).map_err(|e| e.to_string())?;
            Ok(Listener(l, p))
        }

        pub fn accept(&mut self) -> io::Result<Option<Conn>> {
            match self.0.accept() {
                Ok((c, _)) => {
                    c.set_nonblocking(false)?;
                    c.set_read_timeout(Some(Duration::from_millis(200)))?;
                    c.set_write_timeout(Some(Duration::from_secs(2)))?;
                    Ok(Some(c))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.1);
        }
    }

    pub fn wake() {}
}

#[cfg(windows)]
mod ipc {
    use super::BUSY;
    use std::{
        ffi::c_void,
        fs::File,
        io::{self, Read, Write},
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr::{null, null_mut},
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(name: *const u16, open: u32, mode: u32, max: u32, out: u32, inp: u32, timeout: u32, sa: *const c_void) -> *mut c_void;
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
        fn PeekNamedPipe(pipe: *mut c_void, buf: *mut c_void, size: u32, read: *mut u32, avail: *mut u32, left: *mut u32) -> i32;
    }

    const NAME: &str = r"\\.\pipe\discord-ipc-0";

    fn instance(first: bool) -> io::Result<File> {
        let name: Vec<u16> = NAME.encode_utf16().chain([0]).collect();
        let open = 3 | if first { 0x0008_0000 } else { 0 }; // duplex; falha se o Discord já tem o canal
        // modo byte, bloqueante, só clientes locais
        let h = unsafe { CreateNamedPipeW(name.as_ptr(), open, 8, 255, 65536, 65536, 0, null()) };
        if h as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(h as _) })
    }

    pub struct Conn(File);

    impl Read for Conn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut avail = 0u32;
            let h = self.0.as_raw_handle() as *mut c_void;
            if unsafe { PeekNamedPipe(h, null_mut(), 0, null_mut(), &mut avail, null_mut()) } == 0 {
                return Ok(0); // o app fechou
            }
            if avail == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.0.read(buf)
        }
    }

    impl Write for Conn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Sempre há uma instância esperando o próximo app.
    pub struct Listener(Option<File>);

    impl Listener {
        pub fn bind() -> Result<Listener, String> {
            instance(true).map(|f| Listener(Some(f))).map_err(|_| BUSY.into())
        }

        /// Bloqueia até um app conectar (ou `wake`).
        pub fn accept(&mut self) -> io::Result<Option<Conn>> {
            let pipe = match self.0.take() {
                Some(p) => p,
                None => instance(false)?,
            };
            let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle() as *mut c_void, null_mut()) } != 0;
            // 535 = ERROR_PIPE_CONNECTED: o app conectou antes da chamada
            if !ok && io::Error::last_os_error().raw_os_error() != Some(535) {
                return Ok(None);
            }
            self.0 = Some(instance(false)?);
            Ok(Some(Conn(pipe)))
        }
    }

    /// Destrava o `ConnectNamedPipe` para a thread poder sair.
    pub fn wake() {
        let _ = std::fs::OpenOptions::new().read(true).write(true).open(NAME);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, sync::mpsc, time::Instant};

    fn reply(c: &mut UnixStream) -> Value {
        let mut head = [0u8; 8];
        c.read_exact(&mut head).unwrap();
        let mut body = vec![0; u32::from_le_bytes(head[4..].try_into().unwrap()) as usize];
        c.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn app_sets_and_clears_activity() {
        let dir = std::env::temp_dir().join(format!("wr-ipc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let (tx, rx) = mpsc::channel();
        let watcher = watch(move |r| {
            let _ = tx.send(r.map(|a| a.name));
        });
        let wait = Duration::from_secs(2);
        assert_eq!(rx.recv_timeout(wait).unwrap(), Ok(String::new()));
        let t0 = Instant::now();
        let mut c = loop {
            match UnixStream::connect(dir.join("discord-ipc-0")) {
                Ok(c) => break c,
                Err(_) => assert!(t0.elapsed() < wait),
            }
        };
        send(&mut c, 0, &json!({"v": 1, "client_id": "x"})).unwrap();
        assert_eq!(reply(&mut c)["evt"], "READY");
        send(&mut c, 1, &json!({"cmd": "SET_ACTIVITY", "nonce": "1", "args": {"activity": {"name": "Jogo"}}})).unwrap();
        assert_eq!(reply(&mut c)["nonce"], "1");
        assert_eq!(rx.recv_timeout(wait).unwrap(), Ok("Jogo".to_string()));
        drop(c);
        assert_eq!(rx.recv_timeout(wait).unwrap(), Ok(String::new()));
        drop(watcher);
        assert!(!dir.join("discord-ipc-0").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
