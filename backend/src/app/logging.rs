use crate::Paths;
use anyhow::Result;
use std::{
    fs,
    io::{self, Write},
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct LogWriter(Arc<Mutex<(fs::File, fs::File)>>);
impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
        files.0.write_all(bytes)?;
        files.1.write_all(bytes)?;
        io::stderr().write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
        files.0.flush()?;
        files.1.flush()?;
        io::stderr().flush()
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

pub(super) fn initialize(paths: &Paths) -> Result<()> {
    fs::create_dir_all(&paths.logs_dir)?;
    let log = LogWriter(Arc::new(Mutex::new((
        fs::File::create(paths.logs_dir.join("latest.log"))?,
        fs::File::create(paths.logs_dir.join(format!(
            "{}.log",
            chrono::Local::now().format("%d-%m-%Y_%H_%M_%S")
        )))?,
    ))));
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mimir=info".into()),
        )
        .with_writer(log)
        .try_init()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(())
}
