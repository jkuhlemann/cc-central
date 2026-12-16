//! Task ids (`ABC-123`) in branch names, worktree paths and session titles.

/// First task id in `text`: letters, a dash and at least three digits, with
/// an optional `-S01` subtask suffix. `fix/proj-1234-login` → `PROJ-1234`,
/// `fix/b-055-s01-login` → `B-055-S01`. Fewer than three digits (`utf-8`,
/// `s-3`) is not one.
pub fn id_in(text: &str) -> Option<String> {
    let text = text.to_ascii_uppercase();
    let letters = |s: &str| !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_alphabetic());
    let digits = |s: &str, min: usize| s.len() >= min && s.bytes().all(|b| b.is_ascii_digit());
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').find_map(|token| {
        let parts: Vec<&str> = token.split('-').collect();
        let i = parts.windows(2).position(|w| letters(w[0]) && digits(w[1], 3))?;
        let sub = parts.get(i + 2).filter(|p| p.strip_prefix('S').is_some_and(|n| digits(n, 2)));
        Some(match sub {
            Some(s) => format!("{}-{}-{s}", parts[i], parts[i + 1]),
            None => format!("{}-{}", parts[i], parts[i + 1]),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_ids_without_a_task_list() {
        assert_eq!(id_in("fix/b-055-login-guard").as_deref(), Some("B-055"));
        assert_eq!(id_in("/d/app/.claude/worktrees/worktree-m-763-s08-x/src").as_deref(), Some("M-763-S08"));
        assert_eq!(id_in("feat/proj-1234-export").as_deref(), Some("PROJ-1234"));
        assert_eq!(id_in("Review B-575 (and B-576)").as_deref(), Some("B-575"));
        for none in ["main", "feat/s-3", "b2-055", "b-0x5", "utf-8-fix", "B 055", ""] {
            assert_eq!(id_in(none), None, "{none}");
        }
    }
}
