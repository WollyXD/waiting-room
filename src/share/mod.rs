//! Compartilhamento de tela (experimental). Tudo fica nesta pasta; para remover, apague-a junto
//! com `C2S::Share`/`C2S::Media` no protocolo e os trechos "compartilhar tela" de main.rs e da UI.
//!
//! * A mídia usa conexões TCP separadas (mesma porta da sala): `[tipo u8][tamanho u32][dados]`.
//! * Só captura/codifica de verdade quando alguém está assistindo.
//!
//! Para expandir: nova plataforma = um `capture::run` / `audio::run`; novo tipo de mídia = novo `KIND_*`.

use crate::proto::{write_msg, C2S};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub mod relay;

#[cfg_attr(windows, path = "audio_windows.rs")]
#[cfg_attr(not(windows), path = "audio_linux.rs")]
mod audio;
#[cfg_attr(windows, path = "capture_windows.rs")]
#[cfg_attr(not(windows), path = "capture_linux.rs")]
mod capture;
mod play;

pub use capture::sources;

pub const KIND_VIDEO: u8 = 1;
pub const KIND_AUDIO: u8 = 2;
pub const KIND_VIEWERS: u8 = 3;
const MAX_PACKET: usize = 2 * 1024 * 1024;

/// Escolhas de quem compartilha.
#[derive(Clone, Copy)]
pub struct Options {
    pub fps: u32,
    /// altura máxima em pixels (largura proporcional a 16:9)
    pub height: u32,
    pub quality: u8,
}

/// Surdo: o som da tela também fica mudo.
pub static DEAF: AtomicBool = AtomicBool::new(false);

pub fn packet(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(data.len() + 5);
    p.push(kind);
    p.extend_from_slice(&(data.len() as u32).to_le_bytes());
    p.extend_from_slice(data);
    p
}

pub fn read_packet(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let len = u32::from_le_bytes(h[1..].try_into().unwrap()) as usize;
    if len > MAX_PACKET {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok((h[0], data))
}

fn open(server: SocketAddr, token: u32, watch: Option<u16>) -> Result<TcpStream, String> {
    let mut tcp = TcpStream::connect_timeout(&server, Duration::from_secs(4)).map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
    write_msg(&mut tcp, &C2S::Media { token, watch }).map_err(|e| e.to_string())?;
    Ok(tcp)
}

/// Quadro RGB já reduzido.
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub rgb: Vec<u8>,
}

/// Por onde a captura entrega os quadros; o codificador sempre pega o mais recente.
pub struct Sink {
    pub stop: AtomicBool,
    pub opt: Options,
    audio_thread: Mutex<Option<thread::JoinHandle<()>>>,
    viewers: AtomicU8,
    latest: Mutex<Option<Frame>>,
    last_push: Mutex<Instant>,
}

impl Sink {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Vale a pena converter um quadro agora? Sem ninguém assistindo, só 2 por segundo.
    pub fn wants(&self) -> bool {
        let gap = if self.viewers.load(Ordering::Relaxed) > 0 { 750 / self.opt.fps as u64 } else { 500 };
        self.last_push.lock().unwrap().elapsed() >= Duration::from_millis(gap)
    }

    /// Intervalo entre quadros no FPS escolhido.
    pub fn interval(&self) -> Duration {
        Duration::from_micros(1_000_000 / self.opt.fps as u64)
    }

    /// Tamanho de envio para uma origem `w`x`h` (nunca amplia).
    pub fn target_size(&self, w: u32, h: u32) -> (u32, u32) {
        let (mw, mh) = (self.opt.height * 16 / 9, self.opt.height);
        let s = (mw as f32 / w as f32).min(mh as f32 / h as f32).min(1.0);
        (((w as f32 * s) as u32).max(1), ((h as f32 * s) as u32).max(1))
    }

    /// Espera a hora do próximo quadro, descontando o tempo gasto capturando o anterior.
    pub fn pace(&self, next: &mut Instant) {
        thread::sleep(next.saturating_duration_since(Instant::now()));
        *next = (*next + self.interval()).max(Instant::now());
    }

    pub fn push(&self, f: Frame) {
        *self.last_push.lock().unwrap() = Instant::now();
        *self.latest.lock().unwrap() = Some(f);
    }
}

pub enum Event {
    /// começou; texto = o que está sendo compartilhado
    Started(String),
    /// terminou (com motivo, se foi erro)
    Ended(Option<String>),
    /// aviso (ex.: sem som do sistema)
    Note(String),
}

/// Compartilhamento ativo; soltar encerra.
pub struct Sharing {
    sink: Arc<Sink>,
}

impl Sharing {
    /// Encerra e espera o som ser desligado direito (usar ao fechar; pode demorar um pouco).
    pub fn finish(self) {
        self.sink.stop.store(true, Ordering::Relaxed);
        let audio = self.sink.audio_thread.lock().unwrap().take();
        if let Some(t) = audio {
            let _ = t.join();
        }
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.sink.stop.store(true, Ordering::Relaxed);
    }
}

pub fn start(
    server: SocketAddr,
    token: u32,
    source: u64,
    mut opt: Options,
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Sharing {
    opt.fps = opt.fps.clamp(1, 60);
    opt.height = opt.height.clamp(360, 1080);
    opt.quality = opt.quality.clamp(30, 90);
    let sink = Arc::new(Sink {
        opt,
        audio_thread: Mutex::new(None),
        stop: AtomicBool::new(false),
        viewers: AtomicU8::new(0),
        latest: Mutex::new(None),
        last_push: Mutex::new(Instant::now()),
    });
    let s = sink.clone();
    let on_event = Arc::new(on_event);
    thread::spawn(move || {
        let ev = on_event.clone();
        let done = s.clone();
        let result = capture::run(source, &s.clone(), move |label| {
            // a origem foi escolhida: abre a conexão, liga o codificador e o som
            let tcp = open(server, token, None)?;
            let rd = tcp.try_clone().map_err(|e| e.to_string())?;
            let out = Arc::new(Mutex::new(tcp));
            read_viewers(rd, s.clone());
            encode_loop(out.clone(), s.clone());
            share_audio(out, s.clone(), ev.clone());
            ev(Event::Started(label));
            Ok(())
        });
        done.stop.store(true, Ordering::Relaxed);
        on_event(Event::Ended(result.err()));
    });
    Sharing { sink }
}

fn read_viewers(mut rd: TcpStream, sink: Arc<Sink>) {
    thread::spawn(move || {
        while let Ok((kind, data)) = read_packet(&mut rd) {
            if kind == KIND_VIEWERS {
                sink.viewers.store(data.first().copied().unwrap_or(0), Ordering::Relaxed);
            }
        }
        sink.stop.store(true, Ordering::Relaxed); // a sala fechou
    });
}

fn encode_loop(out: Arc<Mutex<TcpStream>>, sink: Arc<Sink>) {
    thread::spawn(move || {
        let mut sent = 0u64; // hash do último quadro enviado
        let mut current: Option<Frame> = None;
        let mut had_viewers = 0;
        let mut spent = Duration::ZERO;
        while !sink.stopped() {
            thread::sleep(sink.interval().saturating_sub(spent).max(Duration::from_millis(2)));
            let began = Instant::now();
            spent = Duration::ZERO;
            let viewers = sink.viewers.load(Ordering::Relaxed);
            if viewers > had_viewers {
                sent = 0; // quem acabou de chegar precisa de um quadro
            }
            had_viewers = viewers;
            if let Some(f) = sink.latest.lock().unwrap().take() {
                current = Some(f);
            }
            let Some(f) = current.as_ref().filter(|_| viewers > 0) else { continue };
            let h = hash(&f.rgb);
            if h == sent {
                continue; // tela parada: nada a enviar
            }
            let mut jpg = Vec::new();
            let ok = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, sink.opt.quality)
                .encode(&f.rgb, f.w, f.h, image::ExtendedColorType::Rgb8)
                .is_ok();
            if ok && jpg.len() <= MAX_PACKET {
                if out.lock().unwrap().write_all(&packet(KIND_VIDEO, &jpg)).is_err() {
                    break;
                }
                sent = h;
                spent = began.elapsed();
            }
        }
        sink.stop.store(true, Ordering::Relaxed);
        let _ = out.lock().unwrap().shutdown(Shutdown::Both);
    });
}

fn hash(data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    h.finish() | 1
}

/// Som do sistema (sem o do próprio app) em Opus estéreo, 20 ms por pacote.
fn share_audio(out: Arc<Mutex<TcpStream>>, sink: Arc<Sink>, on_event: Arc<dyn Fn(Event) + Send + Sync>) {
    let owner = sink.clone();
    let handle = thread::spawn(move || {
        let Ok(mut enc) = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio) else {
            return;
        };
        let _ = enc.set_bitrate(opus::Bitrate::Bits(96_000));
        let mut pending: Vec<i16> = Vec::new();
        let mut packet_out = [0u8; 1500];
        let s = sink.clone();
        let result = audio::run(&s, move |samples: &[i16]| {
            if sink.viewers.load(Ordering::Relaxed) == 0 {
                pending.clear();
                return;
            }
            pending.extend_from_slice(samples);
            while pending.len() >= 1920 {
                if pending[..1920].iter().any(|v| *v != 0) {
                    if let Ok(n) = enc.encode(&pending[..1920], &mut packet_out) {
                        let _ = out.lock().unwrap().write_all(&packet(KIND_AUDIO, &packet_out[..n]));
                    }
                }
                pending.drain(..1920);
            }
        });
        if let Err(e) = result {
            on_event(Event::Note(format!("Compartilhando sem o som do sistema: {e}")));
        }
    });
    *owner.audio_thread.lock().unwrap() = Some(handle);
}

/// Assistindo a tela de alguém; soltar encerra.
pub struct Viewing {
    tcp: TcpStream,
}

impl Drop for Viewing {
    fn drop(&mut self) {
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
}

pub fn watch(
    server: SocketAddr,
    token: u32,
    slot: u16,
    speaker: String,
    on_frame: impl Fn(Frame) + Send + 'static,
    on_end: impl FnOnce() + Send + 'static,
) -> Result<Viewing, String> {
    let tcp = open(server, token, Some(slot))?;
    let mut rd = tcp.try_clone().map_err(|e| e.to_string())?;
    thread::spawn(move || {
        let mut player = play::Player::new(speaker);
        while let Ok((kind, data)) = read_packet(&mut rd) {
            match kind {
                KIND_VIDEO => {
                    if let Some(f) = decode(&data) {
                        on_frame(f);
                    }
                }
                KIND_AUDIO => player.push(&data),
                _ => {}
            }
        }
        on_end();
    });
    Ok(Viewing { tcp })
}

fn decode(data: &[u8]) -> Option<Frame> {
    let mut r = image::ImageReader::with_format(std::io::Cursor::new(data), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    r.limits(limits);
    let img = r.decode().ok()?.into_rgb8();
    Some(Frame { w: img.width(), h: img.height(), rgb: img.into_raw() })
}
