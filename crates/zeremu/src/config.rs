//! Configuração persistida em `<config>/zeremu/config.json`.

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Pasta com as ISOs.
    pub roms_dir: Option<PathBuf>,
    /// Dump da BIOS (rom0, 4 MiB).
    pub bios_path: Option<PathBuf>,
    /// Posição da janela (`WindowPlacement::encode`).
    pub placement: Option<String>,
    /// Pula o menu da BIOS e carrega o jogo direto (boot rápido).
    pub fast_boot: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roms_dir: None,
            bios_path: None,
            placement: None,
            fast_boot: true,
        }
    }
}

fn path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("zeremu").join("config.json"))
}

/// Imagem do memory card da entrada 1 (`<config>/zeremu/memcards/Mcd001.ps2`, formato do
/// PCSX2).
pub fn memcard_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("zeremu").join("memcards").join("Mcd001.ps2"))
}

impl Config {
    /// Carrega do disco; arquivo ausente ou inválido vira configuração padrão.
    pub fn load() -> Self {
        let Some(p) = path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                tracing::warn!(error = %e, path = %p.display(), "config inválida, usando padrão");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = path().context("pasta de configuração do sistema desconhecida")?;
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("criar {}", dir.display()))?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&p, json).with_context(|| format!("gravar {}", p.display()))
    }
}
