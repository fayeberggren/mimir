use anyhow::{Context, Result, bail, ensure};
use chrono::{NaiveDate, Utc};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::config::Config;

const CURRENT: &str = "temperature_2m,relative_humidity_2m,apparent_temperature,is_day,precipitation,rain,showers,snowfall,weather_code,cloud_cover,surface_pressure,wind_speed_10m,wind_direction_10m,wind_gusts_10m";
const DAILY: &str = "weather_code,temperature_2m_max,temperature_2m_min,apparent_temperature_max,apparent_temperature_min,sunrise,sunset,daylight_duration,precipitation_sum,rain_sum,showers_sum,snowfall_sum,precipitation_probability_max,wind_speed_10m_max,wind_gusts_10m_max,wind_direction_10m_dominant,uv_index_max";
const ARCHIVE_DAILY: &str = "weather_code,temperature_2m_max,temperature_2m_min,apparent_temperature_max,apparent_temperature_min,precipitation_sum,rain_sum,snowfall_sum,wind_speed_10m_max,wind_gusts_10m_max,wind_direction_10m_dominant";

pub async fn execute(args: Value, config: &Config, cancel: CancellationToken) -> Result<Value> {
    let configured = config.get_string("weatherLocation");
    let configured = configured.trim();
    ensure!(
        !configured.is_empty(),
        "Weather location is not configured. Ask the user to set Tools > Weather Location in settings before using this tool."
    );
    let (start, end, archive) = date_range(&args, Utc::now().date_naive())?;
    let client = Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(5))
        .user_agent("mimir-weather/1.0")
        .build()?;
    let result = request_json(
        &client,
        "https://geocoding-api.open-meteo.com/v1/search",
        &[
            ("count", "1".into()),
            ("language", "en".into()),
            ("format", "json".into()),
            ("name", configured.into()),
        ],
        &cancel,
    )
    .await?;
    let location = result["results"]
        .as_array()
        .and_then(|results| results.first())
        .filter(|location| location.is_object())
        .with_context(|| format!("No weather location match found for \"{configured}\""))?;
    let latitude = location["latitude"]
        .as_f64()
        .context("Weather geocoding result did not include latitude")?;
    let longitude = location["longitude"]
        .as_f64()
        .context("Weather geocoding result did not include longitude")?;
    let units = units(config);
    let mut params = vec![
        ("latitude", latitude.to_string()),
        ("longitude", longitude.to_string()),
        ("daily", if archive { ARCHIVE_DAILY } else { DAILY }.into()),
        ("timezone", "auto".into()),
        ("temperature_unit", units.0),
        ("wind_speed_unit", units.1),
        ("precipitation_unit", units.2),
    ];
    if !archive {
        params.push(("current", CURRENT.into()));
    }
    if let (Some(start), Some(end)) = (start, end) {
        params.extend([
            ("start_date", start.to_string()),
            ("end_date", end.to_string()),
        ]);
    } else {
        params.push(("forecast_days", "7".into()));
    }
    let url = if archive {
        "https://archive-api.open-meteo.com/v1/archive"
    } else {
        "https://api.open-meteo.com/v1/forecast"
    };
    let forecast = request_json(&client, url, &params, &cancel).await?;
    Ok(json!({"output":forecast_text(configured,location,start,end,archive,&forecast)}))
}

fn date_range(
    args: &Value,
    today: NaiveDate,
) -> Result<(Option<NaiveDate>, Option<NaiveDate>, bool)> {
    let parse = |value: &str| -> Result<Option<NaiveDate>> {
        let value = value.trim();
        if value.is_empty() {
            return Ok(None);
        }
        let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .context("start_date and end_date must be valid calendar dates in YYYY-MM-DD format")?;
        ensure!(
            date.format("%Y-%m-%d").to_string() == value,
            "start_date and end_date must use YYYY-MM-DD format"
        );
        Ok(Some(date))
    };
    let start = parse(args["start_date"].as_str().unwrap_or(""))?;
    let end = parse(
        args["end_date"]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(args["start_date"].as_str().unwrap_or("")),
    )?;
    ensure!(
        start.is_some() || end.is_none(),
        "end_date requires start_date"
    );
    if let (Some(start), Some(end)) = (start, end) {
        ensure!(end >= start, "end_date must be on or after start_date");
        ensure!(
            (end - start).num_days() <= 6,
            "Weather date ranges are limited to 7 days to keep tool output within model context. Request a narrower range."
        );
        ensure!(
            !(start < today && end >= today),
            "Weather date ranges cannot cross historical and forecast data. Use a past-only or today/future-only range."
        );
    }
    Ok((start, end, end.is_some_and(|date| date < today)))
}

fn units(config: &Config) -> (String, String, String) {
    match config.get_string("weatherMeasurementSystem").as_str() {
        "imperial" => ("fahrenheit".into(), "mph".into(), "inch".into()),
        "mixed" => ("celsius".into(), "mph".into(), "mm".into()),
        "custom" => {
            let units = config.get("weatherCustomUnits");
            (
                units["temperature"].as_str().unwrap_or("celsius").into(),
                units["windSpeed"].as_str().unwrap_or("kmh").into(),
                units["precipitation"].as_str().unwrap_or("mm").into(),
            )
        }
        _ => ("celsius".into(), "kmh".into(), "mm".into()),
    }
}

async fn request_json(
    client: &Client,
    url: &str,
    params: &[(&str, String)],
    cancel: &CancellationToken,
) -> Result<Value> {
    tokio::select! {biased;
        _=cancel.cancelled()=>bail!("Weather request cancelled"),
        response=async {
            let response=client.get(url).query(params).send().await?.error_for_status()?;
            let result:Value=response.json().await?;
            ensure!(result.get("error").is_none(),"Weather service error: {}",result["reason"].as_str().unwrap_or("request rejected"));
            Ok(result)
        }=>response,
    }
}

fn number(value: &Value) -> String {
    let value = value.as_f64().unwrap_or(0.0);
    let mut result = format!("{:.1}", if value.abs() < 0.05 { 0.0 } else { value });
    if result.ends_with(".0") {
        result.truncate(result.len() - 2);
    }
    result
}

fn condition(value: &Value) -> String {
    let code = value.as_i64().unwrap_or(-1);
    match code {
        0 => "clear",
        1 => "mainly clear",
        2 => "partly cloudy",
        3 => "overcast",
        45 | 48 => "fog",
        51 | 53 | 55 => "drizzle",
        56 | 57 => "freezing drizzle",
        61 | 63 | 65 => "rain",
        66 | 67 => "freezing rain",
        71 | 73 | 75 => "snow",
        77 => "snow grains",
        80..=82 => "rain showers",
        85 | 86 => "snow showers",
        95 => "thunderstorms",
        96 | 99 => "thunderstorms with hail",
        _ => return format!("weather code {code}"),
    }
    .into()
}

fn forecast_text(
    configured: &str,
    location: &Value,
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
    archive: bool,
    forecast: &Value,
) -> String {
    let mut parts = vec![location["name"].as_str().unwrap_or(configured)];
    if let Some(region) = location["admin1"]
        .as_str()
        .filter(|region| !region.is_empty())
    {
        parts.push(region);
    }
    if let Some(country) = location["country_code"]
        .as_str()
        .or_else(|| location["country"].as_str())
        .filter(|country| !country.is_empty())
    {
        parts.push(country);
    }
    let mut text = format!("Weather for {}", parts.join(", "));
    if let Some(timezone) = forecast["timezone"]
        .as_str()
        .filter(|timezone| !timezone.is_empty())
    {
        text.push_str(&format!(" ({timezone})"));
    }
    text.push_str(". ");
    let unit = |units: &Value, key: &str| units[key].as_str().unwrap_or("").to_owned();
    let current = &forecast["current"];
    let current_units = &forecast["current_units"];
    if !archive && current.is_object() {
        text.push_str(&format!(
            "Current {}: {}, {}{} feels {}{}, humidity {}%, wind {}{}",
            current["time"].as_str().unwrap_or(""),
            condition(&current["weather_code"]),
            number(&current["temperature_2m"]),
            unit(current_units, "temperature_2m"),
            number(&current["apparent_temperature"]),
            unit(current_units, "apparent_temperature"),
            current["relative_humidity_2m"].as_i64().unwrap_or(0),
            number(&current["wind_speed_10m"]),
            unit(current_units, "wind_speed_10m")
        ));
        if current["wind_gusts_10m"].as_f64().unwrap_or(0.0)
            > current["wind_speed_10m"].as_f64().unwrap_or(0.0)
        {
            text.push_str(&format!(
                " gust {}{}",
                number(&current["wind_gusts_10m"]),
                unit(current_units, "wind_gusts_10m")
            ));
        }
        if current["precipitation"].as_f64().unwrap_or(0.0) > 0.0 {
            text.push_str(&format!(
                ", precipitation {}{}",
                number(&current["precipitation"]),
                unit(current_units, "precipitation")
            ));
        }
        text.push_str(". ");
    }
    let daily = &forecast["daily"];
    let daily_units = &forecast["daily_units"];
    if let Some(times) = daily["time"].as_array() {
        let max_days = times.len().min(if start.is_some() { 7 } else { 3 });
        text.push_str(if archive {
            "Daily history: "
        } else {
            "Daily outlook: "
        });
        for index in 0..max_days {
            if index > 0 {
                text.push_str(" | ");
            }
            text.push_str(&format!(
                "{} {}, high {}{}/low {}{}, precip {}{}",
                times[index].as_str().unwrap_or(""),
                condition(&daily["weather_code"][index]),
                number(&daily["temperature_2m_max"][index]),
                unit(daily_units, "temperature_2m_max"),
                number(&daily["temperature_2m_min"][index]),
                unit(daily_units, "temperature_2m_min"),
                number(&daily["precipitation_sum"][index]),
                unit(daily_units, "precipitation_sum")
            ));
            if let Some(probability) = daily["precipitation_probability_max"]
                .as_array()
                .and_then(|values| values.get(index))
                .and_then(Value::as_i64)
            {
                text.push_str(&format!(" ({probability}%)"));
            }
            text.push_str(&format!(
                ", wind up to {}{}",
                number(&daily["wind_speed_10m_max"][index]),
                unit(daily_units, "wind_speed_10m_max")
            ));
        }
        if times.len() > max_days {
            text.push_str(". Additional days omitted.");
        }
    }
    if let (Some(start), Some(end)) = (start, end) {
        text.push_str(&format!(" Requested range: {start} to {end}."));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_invalid_calendar_dates_and_crossing_ranges() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        assert!(date_range(&json!({"start_date":"2026-02-30"}), today).is_err());
        assert!(
            date_range(
                &json!({"start_date":"2026-09-30","end_date":"2026-10-01"}),
                today
            )
            .is_err()
        );
        assert!(date_range(&json!({"end_date":"2026-10-02"}), today).is_err());
        assert!(
            date_range(
                &json!({"start_date":"2026-10-01","end_date":"2026-10-08"}),
                today
            )
            .is_err()
        );
    }
    #[test]
    fn omit_missing_current_in_archive_and_preserve_provider_units() {
        let forecast = json!({"timezone":"America/Los_Angeles","daily":{"time":["2026-09-30"],"weather_code":[61],"temperature_2m_max":[70.5],"temperature_2m_min":[55],"precipitation_sum":[0.2],"wind_speed_10m_max":[15]},
            "daily_units":{"temperature_2m_max":"°F","temperature_2m_min":"°F","precipitation_sum":"inch","wind_speed_10m_max":"mph"}});
        let text = forecast_text("City", &json!({"name":"City"}), None, None, true, &forecast);
        assert!(text.contains("high 70.5°F/low 55°F, precip 0.2inch"));
        assert!(!text.contains("Current"));
    }
}
