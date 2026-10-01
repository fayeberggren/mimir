use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::f64::consts::{E, PI, TAU};

pub fn calculate(input: &Value) -> Result<Value> {
    let op = input["op"].as_str().unwrap_or("");
    let args: Vec<f64> = input["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_f64()
                        .ok_or_else(|| anyhow::anyhow!("args must contain numbers"))
                })
                .collect()
        })
        .unwrap_or_else(|| Ok(vec![]))?;
    let options = &input["options"];
    let degree = options["angle_unit"].as_str().unwrap_or("radian") == "degree";
    let angle = if degree { PI / 180.0 } else { 1.0 };
    let decimals = options["decimals"].as_i64().unwrap_or(0);
    if options.get("angle_unit").is_some()
        && !matches!(
            op,
            "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "atan2"
        )
    {
        bail!("options.angle_unit is only valid for trigonometric operations");
    }
    if options.get("decimals").is_some() && op != "round" {
        bail!("options.decimals is only valid for round");
    }
    let arity = match op {
        "pi" | "tau" | "e" => 0,
        "subtract" | "divide" | "mod" | "power" | "root" | "atan2" => 2,
        "add" | "multiply" => usize::MAX,
        "min" | "max" | "sum" | "avg" => usize::MAX - 1,
        _ => 1,
    };
    if arity == usize::MAX && args.len() < 2 {
        bail!("{op} requires at least 2 arguments");
    }
    if arity == usize::MAX - 1 && args.is_empty() {
        bail!("{op} requires at least 1 argument");
    }
    if arity < usize::MAX - 1 && args.len() != arity {
        bail!("{op} requires exactly {arity} arguments");
    }
    let a = args.first().copied().unwrap_or(0.0);
    let b = args.get(1).copied().unwrap_or(0.0);
    let mut value = match op {
        "pi" => PI,
        "tau" => TAU,
        "e" => E,
        "add" | "sum" => args.iter().sum(),
        "avg" => args.iter().sum::<f64>() / args.len() as f64,
        "subtract" => a - b,
        "multiply" => args.iter().product(),
        "divide" | "mod" => {
            if b == 0.0 {
                bail!("{op} by zero");
            }
            if op == "divide" { a / b } else { a % b }
        }
        "power" => {
            if a == 0.0 && b <= 0.0 {
                bail!("power is undefined for base 0 with a non-positive exponent");
            }
            if a < 0.0 && b.fract() != 0.0 {
                bail!("power with a negative base requires an integer exponent");
            }
            a.powf(b)
        }
        "root" => {
            if b == 0.0 {
                bail!("root degree cannot be zero");
            }
            if a == 0.0 && b < 0.0 {
                bail!("root is undefined for radicand 0 with a negative degree");
            }
            if a < 0.0 {
                if b.fract() != 0.0 || b.abs() % 2.0 != 1.0 {
                    bail!("root of a negative radicand requires an odd integer degree");
                }
                -(-a).powf(1.0 / b)
            } else {
                a.powf(1.0 / b)
            }
        }
        "sqrt" => {
            if a < 0.0 {
                bail!("sqrt is undefined for negative values");
            }
            a.sqrt()
        }
        "abs" => a.abs(),
        "negate" => -a,
        "exp" => a.exp(),
        "ln" | "log10" | "log2" => {
            if a <= 0.0 {
                bail!("{op} is defined only for positive values");
            }
            match op {
                "ln" => a.ln(),
                "log10" => a.log10(),
                _ => a.log2(),
            }
        }
        "sin" => (a * angle).sin(),
        "cos" => (a * angle).cos(),
        "tan" => {
            if (a * angle).cos().abs() <= 1e-15 {
                bail!("tan is undefined for this angle");
            }
            (a * angle).tan()
        }
        "asin" | "acos" => {
            if !(-1.0..=1.0).contains(&a) {
                bail!("{op} is defined only for values in [-1, 1]");
            }
            if op == "asin" {
                a.asin() / angle
            } else {
                a.acos() / angle
            }
        }
        "atan" => a.atan() / angle,
        "atan2" => a.atan2(b) / angle,
        "floor" => a.floor(),
        "ceil" => a.ceil(),
        "trunc" => a.trunc(),
        "round" => {
            let f = 10_f64.powi(decimals as i32);
            (a * f).round() / f
        }
        "min" => args.iter().copied().fold(f64::INFINITY, f64::min),
        "max" => args.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        _ => bail!("Unknown calculator operation: {op}"),
    };
    if !value.is_finite() {
        bail!("{op} produced a non-finite result");
    }
    if value.abs() <= 1e-15 {
        value = 0.0;
    }
    if (value - value.round()).abs() <= 1e-12 * value.abs().max(1.0) {
        value = value.round();
    }
    let number = if value.fract() == 0.0 && value >= i64::MIN as f64 && value < i64::MAX as f64 {
        json!(value as i64)
    } else {
        json!(value)
    };
    let mut result = json!({"operation":op,"args":args,"value":number,"output":value.to_string(),"metadata":{"angle_unit":if degree {"degree"} else {"radian"}}});
    if op == "round" {
        result["metadata"]["decimals"] = json!(decimals);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_math_domains_and_rounds_negative_decimals() {
        assert!(calculate(&json!({"op":"divide","args":[1,0]})).is_err());
        assert_eq!(
            calculate(&json!({"op":"root","args":[-27,3]})).unwrap()["value"],
            -3
        );
        assert_eq!(
            calculate(&json!({"op":"round","args":[1234],"options":{"decimals":-2}})).unwrap()["value"],
            1200
        );
        assert!(calculate(&json!({"op":"exp","args":[10000]})).is_err());
    }
}
