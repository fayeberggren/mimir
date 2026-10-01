use anyhow::{Result, bail};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{Paths, config::Config};

#[path = "ecosystem.rs"]
mod ecosystem;
#[path = "internet.rs"]
mod internet;
#[path = "weather.rs"]
mod weather;

pub async fn execute(
    name: &str,
    args: Value,
    config: &Config,
    _paths: &Paths,
    cancel: CancellationToken,
) -> Result<Value> {
    match name {
        "weather_get_weather" => weather::execute(args, config, cancel).await,
        "internet_testing_run" => internet::execute(args, cancel).await,
        "local_ecosystem_inspect" => ecosystem::execute(cancel).await,
        _ => bail!("Unknown external tool: {name}"),
    }
}
