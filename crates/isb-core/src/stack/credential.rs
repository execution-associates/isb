//! Credentials written into a stack's `environment:` as literals.
//!
//! A literal variable is instance config: plaintext in incus, readable by
//! anyone who can read the instance, and kept in every deployment's
//! history. A credential belongs in a secret (`KEY: {secret: NAME}`), so a
//! deploy refuses a literal that is one beyond reasonable doubt: a URL with
//! a password in it, a private key, or a token by a prefix its issuer
//! reserves. Guesses by variable name or by randomness are left out on
//! purpose: they refuse ordinary settings, and a check people learn to work
//! around protects nothing.

/// A token prefix its issuer reserves: the prefix, the fewest characters
/// that follow it, which characters those are, and what it is.
type Prefix = (&'static str, usize, fn(char) -> bool, &'static str);

/// Why `value` is a credential, or `None`. Never returns the value.
pub fn literal(value: &str) -> Option<&'static str> {
    if url_with_password(value) {
        return Some("a URL with a password in it");
    }
    if value.contains("-----BEGIN ") && value.contains("PRIVATE KEY-----") {
        return Some("a private key");
    }
    const ALNUM: fn(char) -> bool = |c| c.is_ascii_alphanumeric();
    const B64URL: fn(char) -> bool = |c| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    const UPPER_DIGIT: fn(char) -> bool = |c| c.is_ascii_uppercase() || c.is_ascii_digit();
    let tokens: [Prefix; 8] = [
        ("ghp_", 20, ALNUM, "a GitHub token"),
        ("gho_", 20, ALNUM, "a GitHub token"),
        ("github_pat_", 20, B64URL, "a GitHub token"),
        ("sk-", 20, B64URL, "an API secret key"),
        ("xoxb-", 10, B64URL, "a Slack token"),
        ("xoxp-", 10, B64URL, "a Slack token"),
        ("AKIA", 16, UPPER_DIGIT, "an AWS access key"),
        ("eyJ", 10, B64URL, ""),
    ];
    for (prefix, min, class, why) in tokens {
        for (i, _) in value.match_indices(prefix) {
            if value[..i].chars().next_back().is_some_and(B64URL) {
                continue; // inside a longer word
            }
            let rest = &value[i + prefix.len()..];
            let run = rest.chars().take_while(|c| class(*c)).count();
            if prefix == "eyJ" {
                if jwt(rest) {
                    return Some("a signed token (JWT)");
                }
            } else if run >= min && (prefix != "AKIA" || run == 16) {
                return Some(why);
            }
        }
    }
    None
}

/// `scheme://user:password@host`, with a non-empty password.
fn url_with_password(value: &str) -> bool {
    value.match_indices("://").any(|(i, _)| {
        let authority = value[i + 3..]
            .split(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .next()
            .unwrap_or_default();
        authority
            .rsplit_once('@')
            .and_then(|(userinfo, _)| userinfo.split_once(':'))
            .is_some_and(|(_, password)| !password.is_empty())
    })
}

/// The rest of a JWT after its `eyJ`: three base64url parts, the first two
/// of ten characters or more.
fn jwt(rest: &str) -> bool {
    let b64 = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let token: String = rest.chars().take_while(|c| b64(*c) || *c == '.').collect();
    let parts: Vec<&str> = token.split('.').collect();
    parts.len() >= 3 && parts[0].len() >= 7 && parts[1].len() >= 10 && !parts[2].is_empty()
}

#[cfg(test)]
mod tests {
    use super::literal;

    #[test]
    fn credentials_are_caught() {
        for v in [
            "postgres://app:s3cret@db:5432/app",
            "redis://:hunter2@cache:6379",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----",
            "ghp_0123456789abcdefghijABCDEFGHIJ",
            "Bearer sk-proj-abcdefghijklmnopqrstuvwxyz",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ] {
            assert!(literal(v).is_some(), "{v}");
        }
    }

    #[test]
    fn settings_are_left_alone() {
        for v in [
            "postgres://app@db:5432/app",
            "https://auth.example.com/oauth/token",
            "http://user@proxy:3128",
            "true",
            "disk-ghp_",
            "task-sk-1",
            "AKIAIOSFODNN7EXAMPLEXX",
            "eyJ",
            "s3cret-but-not-recognisable",
            "mailto:someone@example.com",
        ] {
            assert!(literal(v).is_none(), "{v}");
        }
    }
}
