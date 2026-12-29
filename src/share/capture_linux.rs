//! Captura no Linux: Wayland pelo portal do sistema + PipeWire; X11 direto (tela inteira).

use super::{Frame, Sink};
use pipewire as pw;
use pw::spa;
use std::{cell::RefCell, os::fd::OwnedFd, rc::Rc, time::Duration};

/// No Wayland quem pergunta o que compartilhar é o próprio sistema; no X11 é a tela inteira.
pub fn sources() -> Vec<(u64, String)> {
    Vec::new()
}

pub fn run(
    _source: u64,
    sink: &Sink,
    ready: impl FnOnce(String) -> Result<(), String>,
) -> Result<(), String> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        portal(sink, ready)
    } else {
        x11(sink, ready)
    }
}

fn portal(sink: &Sink, ready: impl FnOnce(String) -> Result<(), String>) -> Result<(), String> {
    use ashpd::desktop::{
        screencast::{CursorMode, Screencast, SourceType},
        PersistMode,
    };
    async_io::block_on(async {
        let err = |e: ashpd::Error| format!("o sistema não liberou a tela (xdg-desktop-portal): {e}");
        let proxy = Screencast::new().await.map_err(err)?;
        let session = proxy.create_session().await.map_err(err)?;
        proxy
            .select_sources(
                &session,
                CursorMode::Embedded,
                SourceType::Monitor | SourceType::Window,
                false,
                None,
                PersistMode::DoNot,
            )
            .await
            .map_err(err)?;
        let streams = proxy.start(&session, None).await.map_err(err)?.response().map_err(err)?;
        let stream = streams.streams().first().ok_or("nada foi escolhido")?;
        if sink.stopped() {
            return Ok(());
        }
        let window = stream.source_type() == Some(SourceType::Window);
        let node = stream.pipe_wire_node_id();
        let fd = proxy.open_pipe_wire_remote(&session).await.map_err(err)?;
        ready(if window { "Janela" } else { "Desktop" }.into())?;
        let result = pipewire_video(fd, node, sink);
        let _ = session.close().await;
        result
    })
}

#[derive(Default)]
struct Video {
    format: spa::param::video::VideoInfoRaw,
}

fn pipewire_video(fd: OwnedFd, node: u32, sink: &Sink) -> Result<(), String> {
    use spa::param::video::VideoFormat;
    let e = |e: pw::Error| format!("PipeWire: {e}");
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(e)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(e)?;
    let core = context.connect_fd_rc(fd, None).map_err(e)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "waiting-room-tela",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(e)?;

    let lost = Rc::new(RefCell::new(None::<String>));
    let lost2 = lost.clone();
    // o `sink` vive mais que o laço abaixo; o ponteiro evita exigir 'static no callback
    let sink_ptr = sink as *const Sink;
    let _listener = stream
        .add_local_listener_with_user_data(Video::default())
        .state_changed(move |_, _, _, new| match new {
            pw::stream::StreamState::Error(m) => *lost2.borrow_mut() = Some(m),
            pw::stream::StreamState::Unconnected => *lost2.borrow_mut() = Some(String::new()),
            _ => {}
        })
        .param_changed(|_, video, id, param| {
            if let Some(p) = param {
                if id == spa::param::ParamType::Format.as_raw() {
                    let _ = video.format.parse(p);
                }
            }
        })
        .process(move |stream, video| {
            // SAFETY: o listener é destruído antes de `pipewire_video` retornar
            let sink = unsafe { &*sink_ptr };
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            if !sink.wants() {
                return;
            }
            let size = video.format.size();
            let (w, h) = (size.width, size.height);
            let fmt = video.format.format();
            let rgb_order = fmt == VideoFormat::RGBx || fmt == VideoFormat::RGBA;
            let Some(d) = buffer.datas_mut().first_mut() else { return };
            let (offset, len, stride) = {
                let c = d.chunk();
                (c.offset() as usize, c.size() as usize, c.stride())
            };
            let stride = if stride > 0 { stride as usize } else { w as usize * 4 };
            let Some(data) = d.data() else { return };
            let end = (offset + len).min(data.len());
            if w == 0 || h == 0 || len == 0 || offset >= end {
                return;
            }
            if let Some(f) = scale(sink, &data[offset..end], w, h, stride, rgb_order) {
                sink.push(f);
            }
        })
        .register()
        .map_err(e)?;

    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(spa::param::format::FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice, Enum, Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice, Range, Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice, Range, Fraction,
            spa::utils::Fraction { num: sink.opt.fps, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: sink.opt.fps, denom: 1 }
        ),
    );
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(format),
    )
    .map_err(|e| format!("PipeWire: {e:?}"))?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or("PipeWire: formato inválido")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(e)?;

    while !sink.stopped() && lost.borrow().is_none() {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
    }
    let reason = lost.borrow_mut().take();
    match reason {
        Some(m) if !m.is_empty() => Err(m),
        _ => Ok(()),
    }
}

/// BGRx/RGBx -> RGB reduzido (média de 2x2 no ponto amostrado).
fn scale(sink: &Sink, src: &[u8], w: u32, h: u32, stride: usize, rgb_order: bool) -> Option<Frame> {
    let (w, h) = (w as usize, h as usize);
    if src.len() < stride * (h - 1) + w * 4 {
        return None;
    }
    let (tw, th) = sink.target_size(w as u32, h as u32);
    let mut rgb = Vec::with_capacity((tw * th * 3) as usize);
    let (r, b) = if rgb_order { (0, 2) } else { (2, 0) };
    for y in 0..th as usize {
        let sy = y * h / th as usize;
        let (a, c) = (sy * stride, (sy + 1).min(h - 1) * stride);
        for x in 0..tw as usize {
            let sx = x * w / tw as usize;
            let (p, q) = (sx * 4, (sx + 1).min(w - 1) * 4);
            for i in [r, 1, b] {
                let sum = src[a + p + i] as u16 + src[a + q + i] as u16 + src[c + p + i] as u16 + src[c + q + i] as u16;
                rgb.push((sum / 4) as u8);
            }
        }
    }
    Some(Frame { w: tw, h: th, rgb })
}

fn x11(sink: &Sink, ready: impl FnOnce(String) -> Result<(), String>) -> Result<(), String> {
    use x11_dl::xlib;
    let x = xlib::Xlib::open().map_err(|e| e.to_string())?;
    unsafe {
        let display = (x.XOpenDisplay)(std::ptr::null());
        if display.is_null() {
            return Err("não consegui abrir o X11".into());
        }
        let root = (x.XDefaultRootWindow)(display);
        let screen = (x.XDefaultScreen)(display);
        let result = ready("Desktop".into()).and_then(|()| {
            let mut next = std::time::Instant::now();
            while !sink.stopped() {
                sink.pace(&mut next);
                if !sink.wants() {
                    continue;
                }
                let (w, h) = ((x.XDisplayWidth)(display, screen), (x.XDisplayHeight)(display, screen));
                let img = (x.XGetImage)(display, root, 0, 0, w as u32, h as u32, !0, xlib::ZPixmap);
                if img.is_null() {
                    return Err("o X11 não entregou a imagem da tela".into());
                }
                let i = &*img;
                if i.bits_per_pixel == 32 {
                    let stride = i.bytes_per_line as usize;
                    let data = std::slice::from_raw_parts(i.data as *const u8, stride * h as usize);
                    if let Some(f) = scale(sink, data, w as u32, h as u32, stride, false) {
                        sink.push(f);
                    }
                }
                (x.XDestroyImage)(img);
            }
            Ok(())
        });
        (x.XCloseDisplay)(display);
        result
    }
}
