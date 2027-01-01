//! Keep each graph beside all its external weight shards. Only completed
//! downloads become visible to other providers sharing the cache.
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use ort::{environment::Environment, session::Session};

use super::{Model, failure};
use crate::Error;

pub(super) struct Cache {
    root: PathBuf,
    url: String,
    env: Environment,
}

impl Cache {
    pub fn new(root: &Path, model: Model) -> Result<Self, Error> {
        let revision = match model {
            Model::Omni => "4ebc1b97bf1477485371c79d1cf8d5e4e8eebfa0",
            Model::Three => "03619d8ef1abc297947473bcedc99838a59bab39",
        };
        let env = environment()?;
        Ok(Self {
            root: root.join(model.id()).join(revision),
            url: format!(
                "https://huggingface.co/onnx-community/{}/resolve/{revision}",
                model.repo()
            ),
            env,
        })
    }

    pub fn file(&self, name: &str) -> Result<PathBuf, Error> {
        let dest = self.root.join(name);
        if dest.is_file() {
            return Ok(dest);
        }
        let dir = dest.parent().unwrap();
        fs::create_dir_all(dir).map_err(failure)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(failure)?;
        let mut response = ureq::get(format!("{}/{name}", self.url))
            .config()
            .timeout_global(Some(Duration::from_secs(1800)))
            .build()
            .call()
            .map_err(|e| Error::Transport(format!("download {name}: {e}")))?;
        let length = response.body().content_length();
        let size =
            io::copy(&mut response.body_mut().as_reader(), tmp.as_file_mut()).map_err(failure)?;
        if size == 0 || length.is_some_and(|expected| size != expected) {
            return Err(Error::Transport(format!("incomplete download of {name}")));
        }
        if let Err(e) = tmp.persist_noclobber(&dest)
            && !dest.is_file()
        {
            return Err(failure(e));
        }
        Ok(dest)
    }

    pub fn session(&self, name: &str) -> Result<Session, Error> {
        let graph = self.file(&format!("onnx/{name}.onnx"))?;
        self.file(&format!("onnx/{name}.onnx_data"))?;
        if name == "decoder_model_merged_q4" {
            self.file("onnx/decoder_model_merged_q4.onnx_data_1")?;
        }
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        Ok(Session::builder(&self.env)?
            .with_intra_threads(threads)
            .map_err(failure)?
            .with_intra_op_spinning(false)
            .map_err(failure)?
            .commit_from_file(graph)?)
    }
}

// ort allows one environment per process, even after it has been dropped.
// Keep it alive across model switches and independent Local instances.
fn environment() -> Result<Environment, Error> {
    static ENV: Mutex<Option<Environment>> = Mutex::new(None);
    let mut slot = ENV.lock().map_err(|_| failure("runtime lock poisoned"))?;
    if let Some(env) = slot.as_ref() {
        return Ok(env.clone());
    }
    let library = std::env::var_os("ORT_DYLIB_PATH").unwrap_or_else(|| {
        format!(
            "{}onnxruntime{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        )
        .into()
    });
    let env = ort::init_from(library)
        .map_err(failure)?
        .with_telemetry(false)
        .build()?;
    *slot = Some(env.clone());
    Ok(env)
}
