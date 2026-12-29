//! Som do sistema no Windows (10 2004+): loopback por processo, excluindo este app.

use super::Sink;
use std::collections::VecDeque;
use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

pub fn run(sink: &Sink, mut push: impl FnMut(&[i16]) + 'static) -> Result<(), String> {
    let e = |e: wasapi::WasapiError| e.to_string();
    let _ = wasapi::initialize_mta();
    let format = WaveFormat::new(16, 16, &SampleType::Int, 48_000, 2, None);
    let mut client = AudioClient::new_application_loopback_client(std::process::id(), false).map_err(e)?;
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
    client.initialize_client(&format, &Direction::Capture, &mode).map_err(e)?;
    let event = client.set_get_eventhandle().map_err(e)?;
    let capture = client.get_audiocaptureclient().map_err(e)?;
    client.start_stream().map_err(e)?;
    let mut queue = VecDeque::<u8>::new();
    let mut samples = Vec::<i16>::new();
    while !sink.stopped() {
        // sem som tocando o evento pode não disparar: o tempo limite não é erro
        let _ = event.wait_for_event(100);
        while capture.get_next_packet_size().map_err(e)?.unwrap_or(0) > 0 {
            capture.read_from_device_to_deque(&mut queue).map_err(e)?;
        }
        samples.clear();
        while queue.len() >= 2 {
            let a = queue.pop_front().unwrap_or(0);
            let b = queue.pop_front().unwrap_or(0);
            samples.push(i16::from_le_bytes([a, b]));
        }
        if !samples.is_empty() {
            push(&samples);
        }
    }
    let _ = client.stop_stream();
    Ok(())
}
