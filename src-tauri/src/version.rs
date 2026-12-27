use std::cmp::Ordering;

/// Компонент пререлизного или пост-релизного суффикса версии.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PreReleaseToken {
    /// Ранг стадии (`snapshot` < `nightly` < `dev` < `canary` < `experimental` < `test` < `alpha` < `beta` < `milestone` < `insider` < `preview` < `rc`).
    Stage(u8),
    /// Произвольное неотрицательное целое число в каноническом виде без ведущих нулей (`"0"` для нуля).
    Numeric(String),
    Alpha(String),
}

impl Ord for PreReleaseToken {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Stage(a), Self::Stage(b)) => a.cmp(b),
            (Self::Stage(_), _) => Ordering::Less,
            (_, Self::Stage(_)) => Ordering::Greater,
            (Self::Numeric(a), Self::Numeric(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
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

/// Квалификатор релиза: пререлиз < стабильный релиз < пост-релиз (`hotfix`, `patch`, `p`, `r`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReleaseQualifier {
    Pre(Vec<PreReleaseToken>),
    Stable,
    Post(Vec<PreReleaseToken>),
}

impl Ord for ReleaseQualifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Pre(a), Self::Pre(b)) => a.cmp(b),
            (Self::Pre(_), Self::Stable | Self::Post(_)) => Ordering::Less,
            (Self::Stable, Self::Pre(_)) => Ordering::Greater,
            (Self::Stable, Self::Stable) => Ordering::Equal,
            (Self::Stable, Self::Post(_)) => Ordering::Less,
            (Self::Post(_), Self::Pre(_) | Self::Stable) => Ordering::Greater,
            (Self::Post(a), Self::Post(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for ReleaseQualifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Нормализованная версия программы для численного сравнения.
#[derive(Debug, Clone)]
pub struct NormalizedVersion {
    pub parts: Vec<u64>,
    qualifier: ReleaseQualifier,
    pub clean: String,
}

impl PartialEq for NormalizedVersion {
    fn eq(&self, other: &Self) -> bool {
        trimmed_parts(&self.parts) == trimmed_parts(&other.parts)
            && self.qualifier == other.qualifier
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
        self.qualifier.cmp(&other.qualifier)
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

fn prerelease_stage_rank(word: &str) -> Option<u8> {
    match word {
        "snapshot" => Some(5),
        "nightly" => Some(7),
        "dev" => Some(8),
        "canary" => Some(9),
        "experimental" | "exp" => Some(12),
        "test" => Some(14),
        "alpha" | "a" => Some(20),
        "beta" | "b" => Some(30),
        "milestone" | "m" => Some(34),
        "insider" => Some(36),
        "preview" | "pre" => Some(40),
        "rc" => Some(50),
        _ => None,
    }
}

fn is_leading_prerelease_prefix(word: &str) -> bool {
    matches!(
        word,
        "snapshot"
            | "nightly"
            | "dev"
            | "canary"
            | "experimental"
            | "test"
            | "alpha"
            | "beta"
            | "milestone"
            | "insider"
            | "preview"
            | "pre"
            | "rc"
    )
}

fn post_release_stage_rank(word: &str) -> Option<u8> {
    match word {
        "r" => Some(1),
        "p" | "patch" => Some(2),
        "hf" | "hotfix" => Some(3),
        _ => None,
    }
}

fn is_ignorable_platform_suffix(lower: &str) -> bool {
    matches!(
        lower,
        "win"
            | "win32"
            | "win64"
            | "windows"
            | "x64"
            | "x86"
            | "amd64"
            | "arm64"
            | "setup"
            | "installer"
            | "portable"
            | "stable"
            | "release"
            | "final"
    )
}

/// Убирает префиксы (`v`, `ver`, `release-`, `rel-`, `<Name>-`), сохраняет пререлизные префиксы
/// (например `beta-1.2.3`), корректно обрабатывает даты CalVer (`YYYY-MM-DD`), суффиксы `.windows.<N>`,
/// пререлизы (`dev` < `alpha` < `beta` < `preview` < `rc` < `stable`) и пост-релизы (`hotfix`, `patch`, `p`, `r`).
pub fn normalize_version(raw: &str) -> Result<NormalizedVersion, String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return Err("Пустая строка версии".to_string());
    }

    let mut leading_prerelease: Vec<String> = Vec::new();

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
                let lower_head = head.to_ascii_lowercase();
                if is_leading_prerelease_prefix(&lower_head) {
                    leading_prerelease.push(lower_head);
                    s = tail;
                } else {
                    s = tail;
                }
            } else {
                break;
            }
        } else {
            break;
        }
    }

    let without_build = s.split('+').next().unwrap_or("").trim();
    if without_build.is_empty() {
        return Err(format!("Не удалось выделить числовую версию из \"{raw}\""));
    }

    // Сначала распознаём даты CalVer вида `YYYY-MM-DD` (с опциональным суффиксом после `-` или `_`),
    // чтобы не обрезать `2026-01-15` до одного года `2026`.
    if let Some((cal_parts, cal_clean, pre_tail)) = try_parse_calver_date(without_build) {
        let combined_pre = combine_prerelease_strings(&leading_prerelease, pre_tail);
        let (qualifier, suffix_display) = match combined_pre.as_deref() {
            Some(pre_str) => parse_release_qualifier(pre_str),
            None => (ReleaseQualifier::Stable, None),
        };
        let clean = match suffix_display {
            Some(suf) => format!("{cal_clean}-{suf}"),
            None => cal_clean,
        };
        return Ok(NormalizedVersion {
            parts: cal_parts,
            qualifier,
            clean,
        });
    }

    let (core_raw, pre_raw) = split_core_and_suffix(without_build);
    if core_raw.is_empty() {
        return Err(format!("Не удалось выделить числовую версию из \"{raw}\""));
    }

    let (numeric_base, windows_patch) = split_windows_tag_suffix(core_raw)?;

    let mut parts = parse_numeric_segments(numeric_base, raw)?;
    let mut clean = numeric_base.to_string();
    let mut windows_zero_qualifier: Option<ReleaseQualifier> = None;

    if let Some(patch) = windows_patch {
        if patch == 0 {
            windows_zero_qualifier = Some(ReleaseQualifier::Pre(vec![
                PreReleaseToken::Stage(0),
                PreReleaseToken::Alpha("windows".to_string()),
                PreReleaseToken::Numeric("0".to_string()),
            ]));
            clean = format!("{numeric_base}.windows.0");
        } else if patch > 1 {
            // Убираем хвостовые нули перед добавлением номера Windows-сборки,
            // чтобы `v2.47.1.0.windows.2` совпадало с `v2.47.1.windows.2`.
            while parts.len() > 1 && parts.last() == Some(&0) {
                parts.pop();
            }
            parts.push(patch);
            clean = parts
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(".");
        }
    }

    let combined_pre = combine_prerelease_strings(&leading_prerelease, pre_raw);
    let (qualifier, suffix_display) = match combined_pre.as_deref() {
        Some(pre_str) => parse_release_qualifier(pre_str),
        None => match windows_zero_qualifier {
            Some(q) => (q, None),
            None => (ReleaseQualifier::Stable, None),
        },
    };
    if let Some(suf) = suffix_display {
        clean = format!("{clean}-{suf}");
    }

    Ok(NormalizedVersion {
        parts,
        qualifier,
        clean,
    })
}

fn try_parse_calver_date(input: &str) -> Option<(Vec<u64>, String, Option<&str>)> {
    let bytes = input.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year_str = input.get(0..4)?;
    let month_str = input.get(5..7)?;
    let day_str = input.get(8..10)?;
    if !year_str.bytes().all(|b| b.is_ascii_digit())
        || !month_str.bytes().all(|b| b.is_ascii_digit())
        || !day_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let year = year_str.parse::<u64>().ok()?;
    let month = month_str.parse::<u64>().ok()?;
    let day = day_str.parse::<u64>().ok()?;
    if !(1900..=2999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let rest = input.get(10..)?;
    if rest.is_empty() {
        return Some((
            vec![year, month, day],
            format!("{year_str}-{month_str}-{day_str}"),
            None,
        ));
    }
    if let Some(after_sep) = rest.strip_prefix(['-', '_']) {
        let trimmed = after_sep.trim();
        return Some((
            vec![year, month, day],
            format!("{year_str}-{month_str}-{day_str}"),
            (!trimmed.is_empty()).then_some(trimmed),
        ));
    }
    if let Some(after_dot) = rest.strip_prefix('.') {
        let mut parts = vec![year, month, day];
        let (dot_core, dot_pre) = split_core_and_suffix(after_dot);
        if dot_core.is_empty() {
            return None;
        }
        for seg in dot_core.split('.') {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            parts.push(seg.parse::<u64>().ok()?);
        }
        return Some((
            parts,
            format!("{year_str}-{month_str}-{day_str}.{dot_core}"),
            dot_pre,
        ));
    }

    None
}

fn split_core_and_suffix(without_build: &str) -> (&str, Option<&str>) {
    if let Some(idx) = without_build.find(['-', '_']) {
        let base = without_build.get(..idx).unwrap_or("").trim();
        let tail = without_build
            .get(idx + 1..)
            .unwrap_or("")
            .trim();
        (base, (!tail.is_empty()).then_some(tail))
    } else {
        (without_build, None)
    }
}

fn combine_prerelease_strings(leading: &[String], trailing: Option<&str>) -> Option<String> {
    match (leading.is_empty(), trailing.map(str::trim).filter(|s| !s.is_empty())) {
        (true, None) => None,
        (true, Some(t)) => Some(t.to_string()),
        (false, None) => Some(leading.join(".")),
        (false, Some(t)) => Some(format!("{}.{t}", leading.join("."))),
    }
}

fn parse_release_qualifier(pre_raw: &str) -> (ReleaseQualifier, Option<String>) {
    let trimmed = pre_raw.trim();
    if trimmed.is_empty() {
        return (ReleaseQualifier::Stable, None);
    }

    let lower = trimmed.to_ascii_lowercase();
    if is_ignorable_platform_suffix(&lower) {
        return (ReleaseQualifier::Stable, None);
    }

    let raw_tokens = tokenize_suffix(&lower);
    if raw_tokens.is_empty() {
        return (ReleaseQualifier::Stable, None);
    }

    if let Some(SuffixHead::Word(first_word)) = raw_tokens.first() {
        if let Some(post_rank) = post_release_stage_rank(first_word) {
            let mut tokens = Vec::with_capacity(raw_tokens.len());
            tokens.push(PreReleaseToken::Stage(post_rank));
            push_remaining_tokens(&mut tokens, &raw_tokens[1..]);
            return (ReleaseQualifier::Post(tokens), Some(trimmed.to_string()));
        }
        if let Some(pre_rank) = prerelease_stage_rank(first_word) {
            let mut tokens = Vec::with_capacity(raw_tokens.len());
            tokens.push(PreReleaseToken::Stage(pre_rank));
            push_remaining_tokens(&mut tokens, &raw_tokens[1..]);
            return (ReleaseQualifier::Pre(tokens), Some(trimmed.to_string()));
        }
    }

    // Неизвестный суффикс не отбрасываем молча: помещаем ниже стабильного релиза
    // с минимальным рангом стадии, чтобы не выдавать его за финальную версию.
    let mut tokens = Vec::with_capacity(raw_tokens.len() + 1);
    tokens.push(PreReleaseToken::Stage(0));
    push_remaining_tokens(&mut tokens, &raw_tokens);
    (ReleaseQualifier::Pre(tokens), Some(trimmed.to_string()))
}

enum SuffixHead {
    Word(String),
    Number(String),
}

fn tokenize_suffix(lower: &str) -> Vec<SuffixHead> {
    let mut out = Vec::new();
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
                let stripped = num_str.trim_start_matches('0');
                let canonical = if stripped.is_empty() { "0" } else { stripped };
                out.push(SuffixHead::Number(canonical.to_string()));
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
                    out.push(SuffixHead::Word(alpha));
                }
            }
        }
    }
    out
}

fn push_remaining_tokens(out: &mut Vec<PreReleaseToken>, rest: &[SuffixHead]) {
    for item in rest {
        match item {
            SuffixHead::Number(n) => out.push(PreReleaseToken::Numeric(n.clone())),
            SuffixHead::Word(w) => {
                if let Some(rank) = prerelease_stage_rank(w) {
                    out.push(PreReleaseToken::Stage(rank));
                } else {
                    out.push(PreReleaseToken::Alpha(w.clone()));
                }
            }
        }
    }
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

        let git2_padded = normalize_version("v2.47.1.0.windows.2")?;
        assert_eq!(git2_padded, git2);
        assert_eq!(git2_padded.clean, "2.47.1.2");

        let git0 = normalize_version("v2.47.1.windows.0")?;
        let git1_same = normalize_version("v2.47.1.windows.1")?;
        assert!(git0 < git1_same);
        assert!(git1_same < git2);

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
        let snapshot = normalize_version("1.2.3-snapshot")?;
        let nightly = normalize_version("1.2.3-nightly")?;
        let dev = normalize_version("1.2.3-dev")?;
        let canary = normalize_version("1.2.3-canary")?;
        let exp = normalize_version("1.2.3-experimental")?;
        let test = normalize_version("1.2.3-test")?;
        let alpha = normalize_version("1.2.3-alpha")?;
        let beta = normalize_version("1.2.3-beta")?;
        let beta2 = normalize_version("1.2.3-beta.2")?;
        let beta10 = normalize_version("1.2.3-beta.10")?;
        let b2 = normalize_version("1.2.3-b2")?;
        let milestone = normalize_version("1.2.3-milestone.1")?;
        let insider = normalize_version("1.2.3-insider")?;
        let pre = normalize_version("1.2.3-pre")?;
        let preview = normalize_version("1.2.3-preview")?;
        let rc1 = normalize_version("1.2.3-rc1")?;
        let rc2 = normalize_version("1.2.3-rc.2")?;
        let stable = normalize_version("1.2.3")?;
        let r1 = normalize_version("1.2.3-r1")?;
        let p1 = normalize_version("1.2.3-p1")?;
        let patch1 = normalize_version("1.2.3-patch1")?;
        let hotfix1 = normalize_version("1.2.3-hotfix1")?;
        let hotfix2 = normalize_version("1.2.3-hotfix2")?;
        let next = normalize_version("1.2.4-alpha")?;

        assert!(snapshot < nightly);
        assert!(nightly < dev);
        assert!(dev < canary);
        assert!(canary < exp);
        assert!(exp < test);
        assert!(test < alpha);
        assert!(alpha < beta);
        assert!(beta < beta2);
        assert_eq!(beta2, b2);
        assert!(b2 < stable);
        assert!(beta2 < beta10);
        assert!(beta10 < milestone);
        assert!(milestone < insider);
        assert!(insider < pre);
        assert_eq!(pre, preview);
        assert!(preview < rc1);
        assert!(rc1 < rc2);
        assert!(rc2 < stable);
        assert!(beta < stable);
        assert!(stable < r1);
        assert!(r1 < p1);
        assert_eq!(p1, patch1);
        assert!(patch1 < hotfix1);
        assert!(hotfix1 < hotfix2);
        assert!(hotfix2 < next);

        assert_eq!(beta.clean, "1.2.3-beta");
        assert_eq!(rc1.clean, "1.2.3-rc1");
        assert_eq!(hotfix1.clean, "1.2.3-hotfix1");
        assert_eq!(stable.clean, "1.2.3");
        Ok(())
    }

    #[test]
    fn preserves_prerelease_prefixes_underscores_calver_and_huge_prerelease_numbers(
    ) -> Result<(), String> {
        let beta_prefix = normalize_version("beta-1.2.3")?;
        let stable = normalize_version("1.2.3")?;
        assert!(beta_prefix < stable);
        assert_eq!(beta_prefix.clean, "1.2.3-beta");

        let alpha_prefix = normalize_version("alpha-1.2.3")?;
        assert!(alpha_prefix < beta_prefix);

        let underscore_beta = normalize_version("1.2.3_beta")?;
        assert!(underscore_beta < stable);
        assert_eq!(underscore_beta, beta_prefix);

        let unknown_suffix = normalize_version("1.2.3-customtag")?;
        assert!(unknown_suffix < stable);
        assert_eq!(unknown_suffix.clean, "1.2.3-customtag");

        let d1 = normalize_version("2026-01-15")?;
        let d2 = normalize_version("2026-12-31")?;
        assert!(d1 < d2);
        assert_eq!(d1.clean, "2026-01-15");
        assert_eq!(d2.clean, "2026-12-31");

        let n_big = normalize_version("1.2.3-nightly.99999999999999999999")?;
        let n_small = normalize_version("1.2.3-nightly.1")?;
        assert!(n_big > n_small);
        assert_eq!(
            normalize_version("1.2.3-nightly.001")?,
            normalize_version("1.2.3-nightly.1")?
        );

        let win_suffix = normalize_version("1.2.3-win64")?;
        assert_eq!(win_suffix, stable);
        assert_eq!(win_suffix.clean, "1.2.3");

        Ok(())
    }
}
