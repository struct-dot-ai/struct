//! Slack mrkdwn: escaping untrusted text, and cutting escaped text to Slack's limits.
//!
//! Slack treats `&`, `<` and `>` as control characters in every text object, including the
//! fallback text and text inside backticks, which don't stop mentions or links from being parsed:
//! `<!channel>` and `<https://evil|label>` must be escaped even in code. `&` goes first, so the
//! entities just written are not escaped again. Lengths count characters, and a cut never splits an
//! entity.

const ENTITIES: [&str; 3] = ["&amp;", "&lt;", "&gt;"];

/// `text` with Slack's control characters replaced.
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Escaped `text` cut to at most `limit` characters, ending with `...` when cut.
pub fn truncate(text: &str, limit: usize) -> String {
    truncate_with(text, limit, "...")
}

fn truncate_with(text: &str, limit: usize, suffix: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= limit {
        return text.to_string();
    }
    let suffix_length = suffix.chars().count();
    if suffix_length >= limit {
        let cut = cut_before_entity(&characters, limit);
        return characters.iter().take(cut).collect();
    }
    // Cannot overflow: `suffix_length` is below `limit` (checked above).
    #[allow(clippy::arithmetic_side_effects)]
    let cut = cut_before_entity(&characters, limit - suffix_length);
    let mut out: String = characters.iter().take(cut).collect();
    out.push_str(suffix);
    out
}

/// Join escaped lines into one text object of at most `limit` characters: the first line kept
/// whole when it fits, later lines cut from the end.
pub fn fit_section(parts: &[String], limit: usize) -> String {
    let Some((status, rest)) = parts.split_first() else {
        return String::new();
    };
    let status_length = status.chars().count();
    if rest.is_empty() || status_length >= limit {
        return truncate(status, limit);
    }
    let tail = rest.join("\n");
    let joined = format!("{status}\n{tail}");
    if joined.chars().count() <= limit {
        return joined;
    }
    // Cannot overflow: `status_length` is below `limit` (checked above).
    #[allow(clippy::arithmetic_side_effects)]
    let fitted = truncate(&tail, limit - status_length - 1);
    if fitted.is_empty() {
        return status.clone();
    }
    format!("{status}\n{fitted}")
}

/// Where to cut `text` at `budget` characters so the cut doesn't land inside an entity.
fn cut_before_entity(text: &[char], budget: usize) -> usize {
    if budget == 0 {
        return 0;
    }
    // The longest entity is `&amp;`: a cut inside one has its `&` in the four characters before.
    let start = budget.saturating_sub(4);
    let Some(amp) = (start..budget)
        .rev()
        .find(|index| text.get(*index) == Some(&'&'))
    else {
        return budget;
    };
    let partial: String = text.iter().take(budget).skip(amp).collect();
    for entity in ENTITIES {
        if partial.len() < entity.len() && entity.starts_with(&partial) {
            return amp;
        }
    }
    budget
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_ampersand_first() {
        assert_eq!(
            escape("<!channel> & <@U1>"),
            "&lt;!channel&gt; &amp; &lt;@U1&gt;"
        );
    }

    #[test]
    fn a_cut_never_splits_an_entity() {
        let text = escape("ab<cd");
        assert_eq!(text, "ab&lt;cd");
        assert_eq!(truncate(&text, 8), "ab&lt;cd");
        // Seven characters: four for text and three for the suffix; the fourth would split `&lt;`.
        assert_eq!(truncate(&text, 7), "ab...");
        assert_eq!(truncate("abcdef", 2), "ab");
        assert_eq!(truncate("ab&amp;", 3), "ab");
    }

    #[test]
    fn fit_section_keeps_the_first_line_and_cuts_the_rest() {
        let parts = vec!["status".to_string(), "x".repeat(10), "y".repeat(10)];
        assert_eq!(
            fit_section(&parts, 100),
            format!("status\n{}\n{}", "x".repeat(10), "y".repeat(10))
        );
        assert_eq!(
            fit_section(&parts, 15),
            format!("status\n{}...", "x".repeat(5))
        );
        assert_eq!(fit_section(&parts, 9), "status\nxx");
        assert_eq!(fit_section(&parts, 7), "status");
        assert_eq!(fit_section(&parts, 4), "s...");
        assert_eq!(fit_section(&[], 4), "");
    }
}
