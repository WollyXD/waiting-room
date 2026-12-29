//! Atualização pelas releases do GitHub. Usa o `curl` e o `tar` do sistema (o Windows 10+ tem os dois).
//!
//! O repositório é gravado no binário pelo GitHub Actions (`GITHUB_REPOSITORY`); compilando
//! em casa não há de onde atualizar, e nada é consultado.

use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};

const REPO: Option<&str> = option_env!("GITHUB_REPOSITORY");
const ASSET: &str = if cfg!(windows) { "waiting-room-windows.zip" } else { "waiting-room-linux.tar.gz" };
const BINARY: &str = if cfg!(windows) { "waiting-room.exe" } else { "waiting-room" };

#[derive(Clone)]
pub struct Release {
    pub version: String,
    url: String,
}

fn command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // sem janela de console
    }
    c
}

fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = command("curl")
        .args(["-sSfL", "--proto", "=https", "--connect-timeout", "8", "-A", "waiting-room"])
        .args(args)
        .output()
        .map_err(|e| format!("não consegui rodar o curl: {e}"))?;
    if !out.status.success() {
        return Err("falha na conexão com o GitHub".into());
    }
    Ok(out.stdout)
}

/// Existe versão mais nova que a atual? Sem rede ou sem release, fica quieto.
pub fn check() -> Option<Release> {
    let repo = REPO?;
    let body = curl(&["--max-time", "15", &format!("https://api.github.com/repos/{repo}/releases/latest")]).ok()?;
    parse(&body, repo, env!("CARGO_PKG_VERSION"))
}

fn parse(body: &[u8], repo: &str, current: &str) -> Option<Release> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let version = v["tag_name"].as_str()?.trim_start_matches('v').to_string();
    if numbers(&version)? <= numbers(current)? {
        return None;
    }
    let url = v["assets"].as_array()?.iter().find(|a| a["name"] == ASSET)?["browser_download_url"].as_str()?;
    // só baixa do próprio repositório
    url.starts_with(&format!("https://github.com/{repo}/")).then(|| Release { version, url: url.to_string() })
}

fn numbers(v: &str) -> Option<[u32; 3]> {
    let mut n = [0; 3];
    for (i, part) in v.split('.').take(3).enumerate() {
        n[i] = part.parse().ok()?;
    }
    Some(n)
}

/// Baixa e troca o executável. Devolve o caminho para reabrir.
pub fn install(release: &Release) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("pasta do programa não encontrada")?;
    let work = dir.join(".wr-update");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir(&work).map_err(|e| format!("sem permissão para escrever em {}: {e}", dir.display()))?;
    let result = (|| {
        let archive = work.join(ASSET);
        let path = archive.to_str().ok_or("caminho inválido")?;
        curl(&["--max-time", "600", "-o", path, &release.url])?;
        // no Windows, o tar do sistema (bsdtar) abre .zip
        let tar = match std::env::var("SystemRoot") {
            Ok(root) if cfg!(windows) => format!("{root}\\System32\\tar.exe"),
            _ => "tar".into(),
        };
        let ok = command(&tar)
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&work)
            .status()
            .map_err(|e| format!("não consegui rodar o tar: {e}"))?
            .success();
        let new = work.join(BINARY);
        if !ok || !new.is_file() {
            return Err("o pacote baixado veio incompleto".to_string());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        // um programa aberto pode ser renomeado, mas não sobrescrito
        let old = exe.with_extension("old");
        let _ = fs::remove_file(&old);
        fs::rename(&exe, &old).map_err(|e| e.to_string())?;
        if let Err(e) = fs::rename(&new, &exe) {
            let _ = fs::rename(&old, &exe);
            return Err(e.to_string());
        }
        Ok(exe.clone())
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// Apaga o executável antigo que sobrou da última atualização.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = fs::remove_file(exe.with_extension("old"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_from_same_repo() {
        let body = format!(
            r#"{{"tag_name":"v0.12.0","assets":[{{"name":"{ASSET}","browser_download_url":"https://github.com/a/b/releases/download/v0.12.0/{ASSET}"}}]}}"#
        );
        assert_eq!(parse(body.as_bytes(), "a/b", "0.9.5").unwrap().version, "0.12.0");
        assert!(parse(body.as_bytes(), "a/b", "0.12.0").is_none());
        assert!(parse(body.as_bytes(), "x/y", "0.1.0").is_none());
    }
}
