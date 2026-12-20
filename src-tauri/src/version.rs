use std::cmp::Ordering;

/// Компонент пререлизного суффикса версии (например, `beta`, `1`, `rc`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PreReleaseToken {
    Numeric(u64),
    Alpha(String),
}

impl Ord for PreReleaseToken {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseToken {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Нормализованная версия программы для численного сравнения.
#[derive(Debug, Clone)]
pub struct NormalizedVersion {
    pub parts: Vec<u64>,
    prerelease: Option<Vec<PreReleaseToken>>,
    pub clean: String,
}

impl PartialEq for NormalizedVersion {
    fn eq(&self, other: &Self) -> bool {
        trimmed_parts(&self.parts) == trimmed_parts(&other.parts)
            && self.prerelease == other.prerelease
    }
}

impl Eq for NormalizedVersion {}

impl PartialOrd for NormalizedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NormalizedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let base_ord = trimmed_parts(&self.parts).cmp(trimmed_parts(&other.parts));
        if base_ord != Ordering::Equal {
            return base_ord;
        }
        // По правилам SemVer стабильный релиз (`None`) всегда новее пререлиза (`Some(...)`).
        match (&self.prerelease, &other.prerelease) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => a.cmp(b),
        }
    }
}

fn trimmed_parts(parts: &[u64]) -> &[u64] {
    let mut end = parts.len();
    while end > 0 && parts[end - 1] == 0 {
        end -= 1;
    }
    &parts[..end]
}

fn strip_prefix_case_insensitive<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        input.get(prefix.len()..)
    } else {
        None
    }
}

/// Убирает префиксы (`v`, `ver`, `release-`, `rel-`, `<Name>-`), отбрасывает пререлизный суффикс,
/// корректно обрабатывает суффикс `.windows.<N>` и приводит компоненты к `Vec<u64>`.
pub fn normalize_version(raw: &str) -> Result<NormalizedVersion, String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return Err("Пустая строка версии".to_string());
    }

    for _ in 0..3 {
        let trimmed = s.trim_start();
        if let Some(rest) = strip_prefix_case_insensitive(trimmed, "release-") {
            s = rest;
        } else if let Some(rest) = strip_prefix_case_insensitive(trimmed, "rel-") {
            s = rest;
        } else if let Some(rest) = strip_prefix_case_insensitive(trimmed, "ver") {
            let candidate = rest.trim_start_matches(['.', '-', '_', ' ']);
            if candidate.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                s = candidate;
            } else {
                break;
            }
        } else if let Some(rest) = strip_prefix_case_insensitive(trimmed, "v") {
            let candidate = rest.trim_start_matches(['.', '-', '_', ' ']);
            if candidate.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                s = candidate;
            } else {
                break;
            }
        } else if let Some((head, tail)) = trimmed.split_once(['-', '_']) {
            if !head.is_empty()
                && head.chars().all(|c| c.is_ascii_alphabetic())
                && !tail.is_empty()
            {
                s = tail;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    let without_build = s.split('+').next().unwrap_or("").trim();
    let (core_raw, pre_raw) = match without_build.split_once('-') {
        Some((base, tail)) => (base.trim(), Some(tail.trim())),
        None => (without_build, None),
    };
    if core_raw.is_empty() {
        return Err(format!("Не удалось выделить числовую версию из \"{raw}\""));
    }

    let (numeric_base, windows_patch) = split_windows_tag_suffix(core_raw)?;

    let mut parts = parse_numeric_segments(numeric_base, raw)?;
    let mut clean = numeric_base.to_string();

    if let Some(patch) = windows_patch {
        if patch > 1 {
            parts.push(patch);
            clean = format!("{numeric_base}.{patch}");
        }
    }

    let prerelease = pre_raw.and_then(parse_prerelease_tokens);
    if let Some(pre_str) = pre_raw.filter(|_| prerelease.is_some()) {
        clean = format!("{clean}-{pre_str}");
    }

    Ok(NormalizedVersion {
        parts,
        prerelease,
        clean,
    })
}

fn parse_prerelease_tokens(pre_raw: &str) -> Option<Vec<PreReleaseToken>> {
    let trimmed = pre_raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    let known_prefix = [
        "alpha", "beta", "rc", "preview", "pre", "dev", "nightly", "canary", "snapshot", "test",
    ]
    .iter()
    .any(|kw| {
        if let Some(rest) = lower.strip_prefix(kw) {
            rest.is_empty()
                || rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
        } else {
            false
        }
    });

    if !known_prefix {
        return None;
    }

    let mut tokens = Vec::new();
    for segment in lower.split(['.', '-', '_']) {
        if segment.is_empty() {
            continue;
        }
        let mut chars = segment.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_digit() {
                let mut num_str = String::new();
                while let Some(&d) = chars.peek() {
                    if d.is_ascii_digit() {
                        num_str.push(d);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Ok(val) = num_str.parse::<u64>() {
                    tokens.push(PreReleaseToken::Numeric(val));
                }
            } else {
                let mut alpha = String::new();
                while let Some(&a) = chars.peek() {
                    if !a.is_ascii_digit() {
                        alpha.push(a);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if !alpha.is_empty() {
                    tokens.push(PreReleaseToken::Alpha(alpha));
                }
            }
        }
    }

    (!tokens.is_empty()).then_some(tokens)
}

fn split_windows_tag_suffix<'a>(core_raw: &'a str) -> Result<(&'a str, Option<u64>), String> {
    let lower = core_raw.to_ascii_lowercase();
    if let Some(idx) = lower.find(".windows.") {
        let base = core_raw.get(..idx).unwrap_or(core_raw);
        let patch_str = core_raw
            .get(idx + ".windows.".len()..)
            .unwrap_or("")
            .trim();
        let patch = patch_str.parse::<u64>().map_err(|_| {
            format!("Некорректный суффикс версии \"{patch_str}\" в \"{core_raw}\"")
        })?;
        return Ok((base, Some(patch)));
    }
    Ok((core_raw, None))
}

fn parse_numeric_segments(core: &str, raw: &str) -> Result<Vec<u64>, String> {
    let mut parts = Vec::new();
    for segment in core.split('.') {
        let seg = segment.trim();
        if seg.is_empty() || !seg.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("Некорректный сегмент версии \"{seg}\" в \"{raw}\""));
        }
        let value = seg
            .parse::<u64>()
            .map_err(|_| format!("Слишком большое число в версии \"{raw}\""))?;
        parts.push(value);
    }

    if parts.is_empty() {
        return Err(format!("Отсутствуют числовые компоненты версии в \"{raw}\""));
    }

    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_prefixes_and_compares_numerically() -> Result<(), String> {
        let a = normalize_version("v8.9.9.1")?;
        let b = normalize_version("8.9.9")?;
        assert!(a > b);
        assert_eq!(a.clean, "8.9.9.1");

        let v1_10 = normalize_version("v1.10.0")?;
        let v1_2 = normalize_version("1.2.0")?;
        assert!(v1_10 > v1_2);

        let rel = normalize_version("release-22.5.0")?;
        let short = normalize_version("22.5")?;
        assert_eq!(rel, short);
        assert_eq!(rel.clean, "22.5.0");

        let audacity = normalize_version("Audacity-4.0.2")?;
        assert_eq!(audacity.clean, "4.0.2");
        assert_eq!(audacity, normalize_version("4.0.2")?);

        let git1 = normalize_version("v2.56.1.windows.1")?;
        assert_eq!(git1.clean, "2.56.1");
        assert_eq!(git1, normalize_version("2.56.1")?);

        let git2 = normalize_version("v2.47.1.windows.2")?;
        assert_eq!(git2.clean, "2.47.1.2");
        assert!(git2 > normalize_version("2.47.1")?);

        let zip_old = normalize_version("26.03")?;
        let zip_new = normalize_version("26.06")?;
        assert_eq!(zip_old.clean, "26.03");
        assert_eq!(zip_new.clean, "26.06");
        assert!(zip_new > zip_old);

        let pt_tag = normalize_version("v0.102.3101")?;
        let pt_reg = normalize_version("0.102.3101.0")?;
        assert_eq!(pt_tag, pt_reg);

        let fc_tag = normalize_version("V287")?;
        assert_eq!(fc_tag.clean, "287");
        assert_eq!(fc_tag, normalize_version("287.0")?);

        let ev = normalize_version("1.4.1.1032")?;
        assert_eq!(ev.clean, "1.4.1.1032");
        assert!(ev > normalize_version("1.4.1.1026")?);

        let wiz = normalize_version("4.34")?;
        assert_eq!(wiz.clean, "4.34");
        assert!(normalize_version("4.35")? > wiz);

        let qbt = normalize_version("release-5.3.1")?;
        assert!(qbt > normalize_version("5.2.3")?);

        Ok(())
    }

    #[test]
    fn rejects_invalid_versions() {
        assert!(normalize_version("").is_err());
        assert!(normalize_version("latest").is_err());
        assert!(normalize_version("v1.2.abc").is_err());
    }

    #[test]
    fn handles_non_ascii_and_cyrillic_inputs_without_panicking() {
        for raw in [
            "неизвестно",
            "Версия 1.2.3",
            "Релиз",
            "тест-1.2.3",
            "v",
            "ver",
            "rel-",
            "я.windows.2",
            "😀1.0",
        ] {
            assert!(
                normalize_version(raw).is_err(),
                "expected Err without panic for {raw:?}"
            );
        }
    }

    #[test]
    fn orders_stable_version_above_prereleases() -> Result<(), String> {
        let alpha = normalize_version("1.2.3-alpha")?;
        let beta = normalize_version("1.2.3-beta")?;
        let beta2 = normalize_version("1.2.3-beta.2")?;
        let beta10 = normalize_version("1.2.3-beta.10")?;
        let rc1 = normalize_version("1.2.3-rc1")?;
        let rc2 = normalize_version("1.2.3-rc.2")?;
        let stable = normalize_version("1.2.3")?;
        let next = normalize_version("1.2.4-alpha")?;

        assert!(alpha < beta);
        assert!(beta < beta2);
        assert!(beta2 < beta10);
        assert!(beta10 < rc1);
        assert!(rc1 < rc2);
        assert!(rc2 < stable);
        assert!(beta < stable);
        assert!(stable < next);
        assert_eq!(beta.clean, "1.2.3-beta");
        assert_eq!(rc1.clean, "1.2.3-rc1");
        assert_eq!(stable.clean, "1.2.3");
        Ok(())
    }
}
