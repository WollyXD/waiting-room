//! Som do sistema no PipeWire, sem o do próprio app: criamos uma saída virtual, ligamos nela
//! (em paralelo, sem mexer no que você ouve) todos os programas menos este, e gravamos dela.

use super::Sink;
use pipewire as pw;
use pw::{properties::properties, spa, types::ObjectType};
use std::{cell::RefCell, collections::HashMap, rc::Rc, time::Duration};

const SINK_NAME: &str = "waiting-room-share";

#[derive(Default)]
struct Graph {
    /// nó -> é a saída de outro programa?
    apps: HashMap<u32, bool>,
    /// clientes que são este processo
    own_clients: Vec<u32>,
    virtual_sink: Option<u32>,
    /// porta -> (nó, saída?, canal)
    ports: HashMap<u32, (u32, bool, String)>,
    links: HashMap<(u32, u32), pw::link::Link>,
}

pub fn run(sink: &Sink, mut push: impl FnMut(&[i16]) + 'static) -> Result<(), String> {
    let e = |e: pw::Error| format!("PipeWire: {e}");
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(e)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(e)?;
    let core = context.connect_rc(None).map_err(e)?;
    let registry = core.get_registry_rc().map_err(e)?;

    // saída virtual (some sozinha quando esta conexão fecha)
    let _virtual: pw::node::Node = core
        .create_object(
            "adapter",
            &properties! {
                "factory.name" => "support.null-audio-sink",
                "node.name" => SINK_NAME,
                "media.class" => "Audio/Sink",
                "audio.position" => "FL,FR",
                "monitor.channel-volumes" => "false",
                "node.passive" => "true",
                // nunca vira a saída padrão
                "priority.session" => "0",
                "priority.driver" => "0",
            },
        )
        .map_err(e)?;

    let graph = Rc::new(RefCell::new(Graph::default()));
    let (g, g2) = (graph.clone(), graph.clone());
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "waiting-room".into());
    let _reg = registry
        .add_listener_local()
        .global(move |o| {
            let Some(p) = o.props else { return };
            let mut g = g.borrow_mut();
            let num = |k: &str| p.get(k).and_then(|v| v.parse::<u32>().ok());
            match o.type_ {
                ObjectType::Client => {
                    let me = std::process::id();
                    if num("application.process.id") == Some(me) || num("pipewire.sec.pid") == Some(me) {
                        g.own_clients.push(o.id);
                    }
                }
                ObjectType::Node => {
                    if p.get("node.name") == Some(SINK_NAME) {
                        g.virtual_sink = Some(o.id);
                    } else if p.get("media.class") == Some("Stream/Output/Audio") {
                        let ours = ["node.name", "application.name"]
                            .iter()
                            .any(|k| p.get(k).is_some_and(|v| v.contains(&exe)))
                            || num("client.id").is_some_and(|c| g.own_clients.contains(&c));
                        g.apps.insert(o.id, !ours);
                    }
                }
                ObjectType::Port => {
                    if let Some(node) = num("node.id") {
                        let out = p.get("port.direction") == Some("out");
                        let channel = p.get("audio.channel").unwrap_or("MONO").to_string();
                        g.ports.insert(o.id, (node, out, channel));
                    }
                }
                _ => {}
            }
        })
        .global_remove(move |id| {
            let mut g = g2.borrow_mut();
            g.apps.remove(&id);
            g.ports.remove(&id);
            g.links.retain(|(a, b), _| *a != id && *b != id);
        })
        .register();

    let stream = pw::stream::StreamBox::new(
        &core,
        "waiting-room-captura",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            "stream.capture.sink" => "true",
            "target.object" => SINK_NAME,
        },
    )
    .map_err(e)?;
    let mut samples = Vec::<i16>::new();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(d) = buffer.datas_mut().first_mut() else { return };
            let (offset, len) = (d.chunk().offset() as usize, d.chunk().size() as usize);
            let Some(data) = d.data() else { return };
            let end = (offset + len).min(data.len());
            samples.clear();
            samples.extend(data[offset.min(end)..end].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])));
            push(&samples);
        })
        .register()
        .map_err(e)?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::S16LE);
    info.set_rate(48_000);
    info.set_channels(2);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map_err(|e| format!("PipeWire: {e:?}"))?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or("PipeWire: formato inválido")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(e)?;

    while !sink.stopped() {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
        link_apps(&core, &graph);
    }
    // Desliga os programas ANTES de a saída virtual sumir: se ela for removida com eles ligados,
    // o sistema entende que um fone foi desconectado e pausa música/vídeo.
    let links = std::mem::take(&mut graph.borrow_mut().links);
    drop(links);
    let _ = stream.disconnect();
    for _ in 0..6 {
        mainloop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)));
    }
    Ok(())
}

/// Liga cada saída de outro programa à saída virtual (FL->FL, FR->FR, mono->os dois).
fn link_apps(core: &pw::core::CoreRc, graph: &RefCell<Graph>) {
    let mut g = graph.borrow_mut();
    let Some(target) = g.virtual_sink else { return };
    let inputs: Vec<(u32, String)> = g
        .ports
        .iter()
        .filter(|(_, p)| p.0 == target && !p.1)
        .map(|(id, p)| (*id, p.2.clone()))
        .collect();
    let mut wanted = Vec::new();
    for (out, (node, is_out, channel)) in &g.ports {
        if !*is_out || g.apps.get(node) != Some(&true) {
            continue;
        }
        for (input, side) in &inputs {
            if (channel == side || channel == "MONO") && !g.links.contains_key(&(*out, *input)) {
                wanted.push((*node, *out, *input));
            }
        }
    }
    for (node, out, input) in wanted {
        let link = core.create_object::<pw::link::Link>(
            "link-factory",
            &properties! {
                "link.output.node" => node.to_string(),
                "link.output.port" => out.to_string(),
                "link.input.node" => target.to_string(),
                "link.input.port" => input.to_string(),
                "node.passive" => "true",
            },
        );
        if let Ok(link) = link {
            g.links.insert((out, input), link);
        }
    }
}
