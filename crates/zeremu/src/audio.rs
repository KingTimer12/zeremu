//! Saída de som: toca no dispositivo padrão as amostras de 48 kHz que o SPU2 gera.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Taxa de saída do SPU2.
const SPU_RATE: u32 = 48_000;
/// Atraso máximo guardado (200 ms); acima disso as amostras mais velhas são descartadas.
const MAX_QUEUED: usize = SPU_RATE as usize / 5;

/// Fila entre a emulação e o dispositivo. Mantém o stream vivo enquanto existir.
pub struct AudioOut {
    queue: Arc<Mutex<VecDeque<[i16; 2]>>>,
    _stream: cpal::Stream,
}

/// Lê a fila no ritmo do dispositivo, repetindo ou pulando amostras se a taxa não for 48 kHz.
struct Resampler {
    queue: Arc<Mutex<VecDeque<[i16; 2]>>>,
    step: f64,
    pos: f64,
    last: [i16; 2],
}

impl Resampler {
    fn fill<T: cpal::SizedSample>(&mut self, out: &mut [T], channels: usize, conv: fn(i16) -> T) {
        let Ok(mut q) = self.queue.lock() else {
            return;
        };
        for frame in out.chunks_mut(channels) {
            self.pos += self.step;
            while self.pos >= 1.0 {
                self.pos -= 1.0;
                // Fila vazia (emulação lenta): segura a última amostra em vez de estalar.
                if let Some(s) = q.pop_front() {
                    self.last = s;
                }
            }
            for (i, v) in frame.iter_mut().enumerate() {
                *v = conv(self.last[i.min(1)]);
            }
        }
    }
}

impl AudioOut {
    /// Abre o dispositivo de saída padrão.
    ///
    /// # Errors
    /// Sem dispositivo, sem configuração utilizável ou falha ao abrir o stream.
    pub fn open() -> anyhow::Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| anyhow::anyhow!("nenhum dispositivo de som"))?;
        let config = device.default_output_config()?;
        let format = config.sample_format();
        let config: cpal::StreamConfig = config.into();
        let channels = usize::from(config.channels);
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_QUEUED)));
        let mut r = Resampler {
            queue: Arc::clone(&queue),
            step: f64::from(SPU_RATE) / f64::from(config.sample_rate.0),
            pos: 0.0,
            last: [0; 2],
        };
        let err = |e| tracing::warn!(error = %e, "erro no stream de som");
        let stream = match format {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &config,
                move |out: &mut [f32], _| r.fill(out, channels, |s| f32::from(s) / 32768.0),
                err,
                None,
            )?,
            cpal::SampleFormat::I16 => device.build_output_stream(
                &config,
                move |out: &mut [i16], _| r.fill(out, channels, |s| s),
                err,
                None,
            )?,
            other => anyhow::bail!("formato de som não suportado: {other}"),
        };
        stream.play()?;
        Ok(Self {
            queue,
            _stream: stream,
        })
    }

    /// Entrega amostras novas ao dispositivo.
    pub fn push(&self, samples: &[[i16; 2]]) {
        if let Ok(mut q) = self.queue.lock() {
            q.extend(samples.iter().copied());
            let excess = q.len().saturating_sub(MAX_QUEUED);
            q.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "precisa de um dispositivo de som"]
    fn plays_a_short_tone_on_the_default_device() {
        let out = AudioOut::open().expect("dispositivo de som");
        let tone: Vec<[i16; 2]> = (0..SPU_RATE / 10)
            .map(|i| {
                let s = (f64::from(i) * 440.0 * std::f64::consts::TAU / f64::from(SPU_RATE)).sin();
                let v = (s * 3000.0) as i16;
                [v, v]
            })
            .collect();
        out.push(&tone);
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(out.queue.lock().expect("fila").len() < tone.len() / 2, "dispositivo consumiu");
    }
}
