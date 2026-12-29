//! Configuração e perfil salvos em disco.
//! Linux: ~/.config/waiting-room   Windows: %APPDATA%\waiting-room

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub name: String,
    pub room_name: String,
    /// Pares VPN/IPs salvos: "10.0.0.5", "10.0.0.5:45872" ou "10.0.0.0/24"
    pub peers: Vec<String>,
    pub mic: String,
    pub speaker: String,
    pub port: u16,
    /// true = pressionar para falar; false = ativação por voz
    pub ptt: bool,
    /// limiar da ativação por voz, 0..1 na escala do medidor
    pub threshold: f32,
    /// atalhos na ordem de `keys::ACTIONS` ("" = sem atalho), ex.: "Ctrl+Shift+M"
    pub binds: [String; 5],
    pub denoise: bool,
    /// cor do tema e do indicador de fala (0xRRGGBB)
    pub theme: u32,
    pub speak: u32,
    pub anims: Anims,
    /// atividade dos apps via Rich Presence (experimental)
    pub discord_on: bool,
    pub activity_icons: bool,
    pub activity_detail: bool,
    pub activity_progress: bool,
    pub share_fps: u32,
    pub share_height: u32,
    pub share_quality: u8,
    pub check_updates: bool,
    /// ajustes locais por nome de pessoa (volume e "mutar para mim")
    pub people: std::collections::BTreeMap<String, Person>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(default)]
pub struct Anims {
    pub on: bool,
    pub dock: bool,
    pub pages: bool,
    pub popups: bool,
    pub hover: bool,
    pub speaking: bool,
    pub join: bool,
    /// multiplicador de velocidade (0.5 a 2)
    pub speed: f32,
    /// quanto o ícone da barra levanta, em px (2 a 14)
    pub lift: f32,
}

impl Default for Anims {
    fn default() -> Self {
        Anims { on: true, dock: true, pages: true, popups: true, hover: true, speaking: true, join: true, speed: 1.0, lift: 2.0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub struct Person {
    pub volume: f32,
    pub muted: bool,
}

impl Default for Config {
    fn default() -> Self {
        let user = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_default();
        Config {
            name: if user.is_empty() { "Convidado".into() } else { user },
            room_name: "Minha sala".into(),
            peers: vec![],
            mic: String::new(),
            speaker: String::new(),
            port: crate::proto::ROOM_PORT,
            ptt: false,
            threshold: 0.4,
            binds: Default::default(),
            denoise: true,
            theme: 0xFF9A5A,
            speak: 0x4BE3A8,
            anims: Default::default(),
            discord_on: false,
            activity_icons: true,
            activity_detail: true,
            activity_progress: true,
            share_fps: 15,
            share_height: 720,
            share_quality: 65,
            check_updates: true,
            people: Default::default(),
        }
    }
}

pub fn dir() -> PathBuf {
    let d = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("waiting-room");
    let _ = std::fs::create_dir_all(&d);
    d
}

impl Config {
    pub fn load() -> Config {
        std::fs::read(dir().join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(dir().join("config.json"), b);
        }
    }
}

/// kind = "avatar" | "banner"
pub fn load_image(kind: &str) -> Vec<u8> {
    std::fs::read(dir().join(format!("{kind}.jpg"))).unwrap_or_default()
}

pub fn save_image(kind: &str, bytes: &[u8]) {
    let p = dir().join(format!("{kind}.jpg"));
    if bytes.is_empty() {
        let _ = std::fs::remove_file(p);
    } else {
        let _ = std::fs::write(p, bytes);
    }
}
