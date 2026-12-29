//! Toca o som da tela assistida. A saída só é aberta se chegar áudio.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use std::{
    collections::VecDeque,
    sync::{atomic::Ordering, Arc, Mutex},
};

type Queue = Arc<Mutex<VecDeque<[f32; 2]>>>;

pub struct Player {
    speaker: String,
    queue: Queue,
    decoder: Option<opus::Decoder>,
    stream: Option<cpal::Stream>,
    tried: bool,
}

impl Player {
    pub fn new(speaker: String) -> Player {
        let decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).ok();
        Player { speaker, queue: Default::default(), decoder, stream: None, tried: false }
    }

    pub fn push(&mut self, data: &[u8]) {
        let Some(dec) = &mut self.decoder else { return };
        let mut pcm = [0f32; 5760 * 2];
        let Ok(n) = dec.decode_float(data, &mut pcm, false) else { return };
        if !self.tried {
            self.tried = true;
            self.stream = open(&self.speaker, self.queue.clone());
        }
        let mut q = self.queue.lock().unwrap();
        q.extend(pcm[..n * 2].chunks_exact(2).map(|c| [c[0], c[1]]));
        // atraso demais acumulado: descarta o mais antigo
        while q.len() > 48_000 / 4 {
            q.pop_front();
        }
    }
}

fn open(speaker: &str, q: Queue) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let chosen = host
        .output_devices()
        .ok()
        .and_then(|mut d| d.find(|d| d.name().is_ok_and(|n| n == speaker)));
    let dev = chosen.or_else(|| host.default_output_device())?;
    let cfg = dev.default_output_config().ok()?;
    let fmt = cfg.sample_format();
    let cfg: cpal::StreamConfig = cfg.into();
    let stream = match fmt {
        SampleFormat::F32 => build::<f32>(&dev, &cfg, q),
        SampleFormat::I16 => build::<i16>(&dev, &cfg, q),
        SampleFormat::U16 => build::<u16>(&dev, &cfg, q),
        SampleFormat::I32 => build::<i32>(&dev, &cfg, q),
        _ => None,
    }?;
    stream.play().ok()?;
    Some(stream)
}

fn build<T>(dev: &cpal::Device, cfg: &cpal::StreamConfig, q: Queue) -> Option<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = cfg.channels.max(1) as usize;
    let step = 48_000.0 / cfg.sample_rate.0 as f64;
    let (mut pos, mut cur) = (1.0f64, [0f32; 2]);
    dev.build_output_stream(
        cfg,
        move |data: &mut [T], _| {
            let mut q = q.lock().unwrap();
            let silent = super::DEAF.load(Ordering::Relaxed);
            for frame in data.chunks_mut(ch) {
                while pos >= 1.0 {
                    cur = q.pop_front().unwrap_or([0.0; 2]);
                    pos -= 1.0;
                }
                pos += step;
                for (i, o) in frame.iter_mut().enumerate() {
                    let v = if silent { 0.0 } else if ch == 1 { (cur[0] + cur[1]) * 0.5 } else if i < 2 { cur[i] } else { 0.0 };
                    *o = T::from_sample(v);
                }
            }
        },
        |e| eprintln!("[tela] som: {e}"),
        None,
    )
    .ok()
}
