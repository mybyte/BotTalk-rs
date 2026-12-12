//! Voyage runs on one dedicated CPU worker. Neither inference nor downloading
//! model files happens while holding a database transaction.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufReader, Write},
    path::Path,
    sync::mpsc::{self, SyncSender},
    time::Duration,
};
use v4nano_embed::V4Nano;

const REVISION: &str = "fb6f32cceb63b6eac92e1fdc08e00d03c41cdf5a";
const FILES: [(&str, &str); 3] = [
    (
        "onnx/model_quantized.onnx",
        "e2999ae63b575e34b7bef6a513f48c7f7701cebfb1bfffcb9db23ab0db324157",
    ),
    (
        "onnx/model_quantized.onnx_data",
        "db94fc1655db1a1b55f67f7019ebbd803142f54e1bd83cfd1c2d6faadd6a648c",
    ),
    (
        "tokenizer.json",
        "c40c3736449ad0f4084a187dfe16f6850b2a2933dfe041394f850608b2890140",
    ),
];
pub const DIMS: usize = 512;
pub const QUERY_PREFIX: &str = "Represent the query for retrieving supporting documents: ";

pub fn fingerprint() -> String {
    let mut sha = Sha256::new();
    sha.update(format!(
        "voyage-4-nano/{REVISION}/1024/{DIMS}/int8/l2/{QUERY_PREFIX}"
    ));
    for (_, digest) in FILES {
        sha.update(digest);
    }
    hex::encode(sha.finalize())
}

fn verify(path: &Path, digest: &str) -> Result<()> {
    let mut src = BufReader::new(
        File::open(path)
            .with_context(|| format!("missing {}. Run bottalk fetch-model", path.display()))?,
    );
    let mut hash = Sha256::new();
    std::io::copy(&mut src, &mut hash)?;
    ensure!(
        hex::encode(hash.finalize()) == digest,
        "checksum mismatch for {}",
        path.display()
    );
    Ok(())
}

pub fn fetch(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;
    for (remote, digest) in FILES {
        let path = dir.join(Path::new(remote).file_name().unwrap());
        if path.exists() {
            verify(&path, digest)?;
            continue;
        }
        let url = format!(
            "https://huggingface.co/onnx-community/voyage-4-nano-ONNX/resolve/{REVISION}/{remote}"
        );
        eprintln!("Fetching {remote}");
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        client
            .get(url)
            .send()?
            .error_for_status()?
            .copy_to(&mut file)?;
        file.flush()?;
        verify(file.path(), digest)?;
        file.persist_noclobber(path)?;
    }
    Ok(())
}

pub trait Embedder: Send + Sync {
    fn embed(&self, text: &str) -> Result<Vec<i8>>;
}

type Job = (String, mpsc::Sender<Result<Vec<i8>>>);
pub struct Voyage(SyncSender<Job>);

impl Voyage {
    pub fn load(dir: &Path, threads: usize) -> Result<Self> {
        for (remote, digest) in FILES {
            verify(&dir.join(Path::new(remote).file_name().unwrap()), digest)?;
        }
        let mut model = V4Nano::load(
            dir.join("model_quantized.onnx"),
            dir.join("tokenizer.json"),
            1024,
            Some(threads),
        )?;
        let (send, recv) = mpsc::sync_channel::<Job>(8);
        std::thread::Builder::new()
            .name("voyage".into())
            .spawn(move || {
                while let Ok((text, reply)) = recv.recv() {
                    let result = model
                        .embed(&[text])
                        .map_err(anyhow::Error::from)
                        .and_then(|v| quantize(v.first().context("missing Voyage output")?));
                    let _ = reply.send(result);
                }
            })?;
        let worker = Self(send);
        worker
            .embed(&format!("{QUERY_PREFIX}BotTalk startup check"))
            .context("Voyage self-test failed")?;
        Ok(worker)
    }
}

impl Embedder for Voyage {
    fn embed(&self, text: &str) -> Result<Vec<i8>> {
        let (tx, rx) = mpsc::channel();
        self.0
            .send((text.to_owned(), tx))
            .map_err(|_| anyhow::anyhow!("Voyage worker stopped"))?;
        rx.recv().context("Voyage worker interrupted")?
    }
}

fn quantize(raw: &[f32]) -> Result<Vec<i8>> {
    ensure!(
        raw.len() == v4nano_embed::DIM && raw.iter().all(|x| x.is_finite()),
        "invalid Voyage output"
    );
    let prefix = &raw[..DIMS];
    let norm = prefix.iter().map(|x| x * x).sum::<f32>().sqrt();
    ensure!(norm.is_finite() && norm > 0.0, "empty embedding");
    let unit: Vec<_> = prefix.iter().map(|x| x / norm).collect();
    let scale = 127.0 / unit.iter().map(|x| x.abs()).fold(0.0, f32::max);
    Ok(unit
        .into_iter()
        .map(|x| (x * scale).round().clamp(-128., 127.) as i8)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires BOTTALK_MODEL_DIR with the verified Voyage-4-Nano model"]
    fn reference_embedding_bytes() -> Result<()> {
        // SHA-256 of native moofile 1.5.0 BSON vector payloads, including
        // the INT8 type byte and padding byte. The query prefix is significant.
        let dir = std::env::var("BOTTALK_MODEL_DIR")?;
        let model = Voyage::load(Path::new(&dir), 2)?;
        let query = format!("{QUERY_PREFIX}The override code for station six is amberwillow");
        let summary = "Check the handover notes during the evening shift.";
        let document = format!(
            "{summary}\n\nThe override code for station six is amberwillow. Enter it at the west gate."
        );
        for (text, expected) in [
            (
                query.as_str(),
                "f869209f632eadfee836b8c59fd864dc60e20c0be3839fb83d84943d73cf745c",
            ),
            (
                summary,
                "7fa5e18038fe07f8a527b6abe431a4f7ec8cb678b5c20d57983e17c87e65c1dd",
            ),
            (
                document.as_str(),
                "c7c18648b611adf8405d97257272869495fd7ad95c4f59ecab9539ab647182b2",
            ),
        ] {
            let mut payload = vec![3, 0];
            payload.extend(model.embed(text)?.into_iter().map(|n| n as u8));
            assert_eq!(hex::encode(Sha256::digest(&payload)), expected);
        }
        Ok(())
    }

    #[test]
    fn missing_and_tampered_files_fail_offline() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(Voyage::load(dir.path(), 2).is_err());
        std::fs::write(dir.path().join("model_quantized.onnx"), b"bad graph")?;
        assert!(
            Voyage::load(dir.path(), 2)
                .err()
                .unwrap()
                .to_string()
                .contains("checksum")
        );
        Ok(())
    }
    #[test]
    fn quantization_and_width() {
        let mut vector = vec![0.0; 2048];
        assert!(quantize(&vector).is_err());
        vector[0] = -1.;
        // Avoid a half-integer that can land on either side after f32 L2 scaling.
        vector[1] = 0.25;
        vector[512] = 100.;
        let codes = quantize(&vector).unwrap();
        assert_eq!(codes.len(), 512);
        assert_eq!(&codes[..2], &[-127, 32]);
        vector[0] = f32::NAN;
        assert!(quantize(&vector).is_err());
    }
}
