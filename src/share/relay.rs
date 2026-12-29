//! Lado do anfitrião: repassa a mídia de quem compartilha para quem assiste.
//! Cada espectador tem uma fila curta; quem está lento perde quadros sem atrasar os outros.

use super::{packet, read_packet, KIND_AUDIO, KIND_VIDEO, KIND_VIEWERS};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

struct Channel {
    sharer: TcpStream,
    last_video: Option<Arc<Vec<u8>>>,
    viewers: Vec<(u64, u16, TcpStream, SyncSender<Arc<Vec<u8>>>)>,
    id: u64,
}

impl Channel {
    fn tell_count(&self) {
        let _ = (&self.sharer).write_all(&packet(KIND_VIEWERS, &[self.viewers.len() as u8]));
    }

    fn close(&self) {
        let _ = self.sharer.shutdown(Shutdown::Both);
        for v in &self.viewers {
            let _ = v.2.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Default)]
pub struct Relay {
    channels: Mutex<HashMap<u16, Channel>>,
}

impl Relay {
    /// Encerra o que a pessoa compartilha (parou ou saiu).
    pub fn stop_share(&self, slot: u16) {
        if let Some(c) = self.channels.lock().unwrap().remove(&slot) {
            c.close();
        }
    }

    /// A pessoa saiu da sala: fecha o compartilhamento dela e o que ela assistia.
    pub fn leave(&self, slot: u16) {
        self.stop_share(slot);
        for c in self.channels.lock().unwrap().values() {
            for v in c.viewers.iter().filter(|v| v.1 == slot) {
                let _ = v.2.shutdown(Shutdown::Both);
            }
        }
    }

    pub fn close_all(&self) {
        for (_, c) in self.channels.lock().unwrap().drain() {
            c.close();
        }
    }

    /// Conexão de quem compartilha (bloqueia até fechar).
    pub fn serve_sharer(&self, slot: u16, mut tcp: TcpStream) {
        let id = crate::proto::rand_u64();
        let Ok(back) = tcp.try_clone() else { return };
        let _ = back.set_write_timeout(Some(Duration::from_secs(1)));
        let old = self
            .channels
            .lock()
            .unwrap()
            .insert(slot, Channel { sharer: back, last_video: None, viewers: vec![], id });
        if let Some(c) = old {
            c.close();
        }
        let _ = tcp.set_read_timeout(None);
        while let Ok((kind, data)) = read_packet(&mut tcp) {
            if kind != KIND_VIDEO && kind != KIND_AUDIO {
                continue;
            }
            let p = Arc::new(packet(kind, &data));
            let mut channels = self.channels.lock().unwrap();
            let Some(c) = channels.get_mut(&slot).filter(|c| c.id == id) else { break };
            if kind == KIND_VIDEO {
                c.last_video = Some(p.clone());
            }
            for v in &c.viewers {
                let _ = v.3.try_send(p.clone());
            }
        }
        let mut channels = self.channels.lock().unwrap();
        if channels.get(&slot).is_some_and(|c| c.id == id) {
            if let Some(c) = channels.remove(&slot) {
                c.close();
            }
        }
    }

    /// Conexão de quem assiste (bloqueia até fechar).
    pub fn serve_viewer(&self, viewer: u16, sharer: u16, mut tcp: TcpStream) {
        let id = crate::proto::rand_u64();
        let (tx, rx) = sync_channel::<Arc<Vec<u8>>>(8);
        let (Ok(mut out), Ok(handle)) = (tcp.try_clone(), tcp.try_clone()) else { return };
        let _ = out.set_write_timeout(Some(Duration::from_secs(5)));
        {
            let mut channels = self.channels.lock().unwrap();
            let Some(c) = channels.get_mut(&sharer) else {
                let _ = tcp.shutdown(Shutdown::Both);
                return;
            };
            if let Some(p) = &c.last_video {
                let _ = tx.try_send(p.clone());
            }
            c.viewers.push((id, viewer, handle, tx));
            c.tell_count();
        }
        thread::spawn(move || {
            while let Ok(p) = rx.recv() {
                if out.write_all(&p).is_err() {
                    break;
                }
            }
            let _ = out.shutdown(Shutdown::Both);
        });
        // quem assiste não manda nada: a leitura só termina quando ele fecha
        let _ = tcp.set_read_timeout(None);
        let mut buf = [0u8; 16];
        while matches!(tcp.read(&mut buf), Ok(n) if n > 0) {}
        if let Some(c) = self.channels.lock().unwrap().get_mut(&sharer) {
            c.viewers.retain(|v| v.0 != id);
            c.tell_count();
        }
    }
}
