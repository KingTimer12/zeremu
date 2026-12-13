//! Núcleo do zeremu.
//!
//! Estado atual (experimental): lê imagens ISO de PS2 (ISO 9660), identifica o jogo pelo
//! `SYSTEM.CNF`, valida dumps de BIOS, carrega o ELF de boot na RAM do EE e executa um
//! interpretador parcial do R5900. GS, VU, IOP e SPU2 ainda não existem.

pub mod bios;
pub mod bus;
pub mod disc;
pub mod ee;
pub mod elf;
pub mod error;
pub mod iso;
pub mod machine;

pub use bios::BiosInfo;
pub use disc::{GameInfo, Region};
pub use error::{Error, Result};
pub use machine::{Machine, RunReport, StopReason};
