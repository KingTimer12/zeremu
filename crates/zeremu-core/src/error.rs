//! Erros do núcleo.
use std::path::PathBuf;

/// Erro do núcleo.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("falha de E/S em {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("falha de E/S")]
    IoBare(#[from] std::io::Error),
    #[error("imagem ISO inválida: {0}")]
    InvalidIso(&'static str),
    #[error("arquivo não encontrado no disco: {0}")]
    FileNotFound(String),
    #[error("SYSTEM.CNF sem linha BOOT2 (não é um disco de PS2?)")]
    NoBoot2,
    #[error("BIOS inválida: {0}")]
    InvalidBios(&'static str),
    #[error("ELF inválido: {0}")]
    InvalidElf(&'static str),
    #[error("savestate inválido: {0}")]
    InvalidState(String),
}

/// Resultado do núcleo.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}
