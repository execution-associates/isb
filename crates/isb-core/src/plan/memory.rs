//! Docker memory sizes in incus' units.

/// Translate a docker memory size (`512m`, `8g`, `1073741824`) to
/// incus' units (`512MiB`, `8GiB`, bytes). Docker's units are binary, so `g`
/// and `GB` are GiB. incus' binary units (`8GiB`) and `50%` pass through.
pub fn memory_limit(m: &str) -> std::result::Result<String, String> {
    let t = m.trim();
    let split = t
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(t.len());
    let (num, unit) = (&t[..split], t[split..].trim());
    if num.is_empty() || num.parse::<u64>().is_err() {
        // incus parses sizes as integers, so 1.5g has to be written 1536m.
        return Err(format!("{m:?} is not a whole size (e.g. 512m, 8g, 8GiB)"));
    }
    let suffix = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => "",
        "k" | "kb" => "KiB",
        "m" | "mb" => "MiB",
        "g" | "gb" => "GiB",
        "t" | "tb" => "TiB",
        // incus' own binary spellings, and percentages.
        "%" | "kib" | "mib" | "gib" | "tib" => return Ok(t.to_string()),
        _ => {
            return Err(format!(
                "{m:?}: unknown unit {unit:?} (b, k, m, g, t, KiB, MiB, GiB, TiB or %)"
            ));
        }
    };
    Ok(format!("{num}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_memory_units() {
        assert_eq!(memory_limit("512m").unwrap(), "512MiB");
        assert_eq!(memory_limit("8g").unwrap(), "8GiB");
        // Docker reads GB as GiB too.
        assert_eq!(memory_limit("8GB").unwrap(), "8GiB");
        assert_eq!(memory_limit("8GiB").unwrap(), "8GiB");
        assert_eq!(memory_limit("50%").unwrap(), "50%");
        assert_eq!(memory_limit("1073741824").unwrap(), "1073741824");
        assert!(memory_limit("1.5g").is_err());
        assert!(memory_limit("8 parsecs").is_err());
    }
}
