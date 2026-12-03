//! Who commits are made as (`user.name` / `user.email`), for one repository
//! or for all of them, and `Co-authored-by:` trailers for pairing.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

use crate::git::{self, GitError, Result};

/// A setting and the config file it comes from.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Setting {
    pub value: String,
    /// As `git config --show-scope` names it: "local", "global", "system",
    /// "worktree" or "command".
    pub scope: String,
}

/// What the next commit will be made as; a part is None when git has none.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub name: Option<Setting>,
    pub email: Option<Setting>,
}

fn read(repo: &Path, key: &str) -> Result<Option<Setting>> {
    // Exits with 1 when the key isn't set anywhere.
    let out = git::output(repo, &["config", "--show-scope", "--get", key])?;
    let text = String::from_utf8_lossy(&out.stdout);
    let Some((scope, value)) = text.trim_end_matches(['\n', '\r']).split_once('\t') else {
        return Ok(None);
    };
    Ok(
        (out.status.success() && !value.trim().is_empty()).then(|| Setting {
            value: value.to_string(),
            scope: scope.to_string(),
        }),
    )
}

pub fn identity(repo: &Path) -> Result<Identity> {
    Ok(Identity {
        name: read(repo, "user.name")?,
        email: read(repo, "user.email")?,
    })
}

fn check_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.contains(['<', '>', '\n', '\r', '\0']) {
        return Err(GitError::Failed("That isn't a usable name".into()));
    }
    Ok(name)
}

fn check_email(email: &str) -> Result<&str> {
    let email = email.trim();
    if email.is_empty()
        || email.starts_with('-')
        || email.contains(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '\0'))
    {
        return Err(GitError::Failed("That isn't a usable email".into()));
    }
    Ok(email)
}

/// Sets the name and email for this repository only, or with `global` for
/// every repository of this user that doesn't set its own.
pub fn set(repo: &Path, global: bool, name: &str, email: &str) -> Result<()> {
    let name = check_name(name)?;
    let email = check_email(email)?;
    let scope = if global { "--global" } else { "--local" };
    git::run(repo, &["config", scope, "user.name", name])?;
    git::run(repo, &["config", scope, "user.email", email]).map(drop)
}

/// Drops this repository's own name and email, so the global ones apply.
pub fn reset_local(repo: &Path) -> Result<()> {
    for key in ["user.name", "user.email"] {
        // Exits with 5 when it isn't set, which is fine.
        git::output(repo, &["config", "--local", "--unset-all", key])?;
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    pub name: String,
    pub email: String,
}

/// Commits looked at for co-author suggestions.
const AUTHORS_FROM: &str = "-n2000";
/// Suggestions returned at most.
const MAX_AUTHORS: usize = 50;

/// People who wrote commits here lately, most commits first. One entry per
/// email, with the name they used most recently.
pub fn recent_authors(repo: &Path) -> Result<Vec<Person>> {
    if !git::has_head(repo)? {
        return Ok(Vec::new());
    }
    let raw = git::run(repo, &["log", AUTHORS_FROM, "--format=%aN%x00%aE"])?;
    Ok(rank_authors(&raw))
}

fn rank_authors(raw: &str) -> Vec<Person> {
    // Email (folded) -> position of first sight, commit count, person.
    let mut seen: HashMap<String, (usize, usize, Person)> = HashMap::new();
    for line in raw.lines() {
        let Some((name, email)) = line.split_once('\0') else {
            continue;
        };
        if check_name(name).is_err() || check_email(email).is_err() {
            continue;
        }
        let order = seen.len();
        seen.entry(email.to_lowercase())
            .or_insert_with(|| {
                (
                    order,
                    0,
                    Person {
                        name: name.trim().to_string(),
                        email: email.trim().to_string(),
                    },
                )
            })
            .1 += 1;
    }
    let mut ranked: Vec<_> = seen.into_values().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .take(MAX_AUTHORS)
        .map(|(_, _, person)| person)
        .collect()
}

/// `message` with a `Co-authored-by:` trailer for each person, after any
/// trailers it already has. People it already names aren't added twice.
pub fn with_co_authors(repo: &Path, message: &str, co_authors: &[Person]) -> Result<String> {
    if co_authors.is_empty() || message.trim().is_empty() {
        return Ok(message.to_string());
    }
    let trailers = co_authors
        .iter()
        .map(|p| {
            Ok(format!(
                "Co-authored-by: {} <{}>",
                check_name(&p.name)?,
                check_email(&p.email)?
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut args = vec!["interpret-trailers", "--if-exists", "addIfDifferent"];
    for trailer in &trailers {
        args.extend(["--trailer", trailer]);
    }
    git::run_with_input(repo, &args, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gitgud-identity-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git::run(&dir, &["init", "-q", "-b", "main"]).unwrap();
        git::run(&dir, &["config", "commit.gpgsign", "false"]).unwrap();
        dir
    }

    #[test]
    fn sets_and_resets_a_repository_identity() {
        let dir = repo("set");
        set(&dir, false, "  Ada Lovelace ", "ada@example.com").unwrap();
        let id = identity(&dir).unwrap();
        assert_eq!(
            id.name,
            Some(Setting {
                value: "Ada Lovelace".into(),
                scope: "local".into()
            })
        );
        assert_eq!(id.email.unwrap().value, "ada@example.com");

        // The next commit is made as that identity.
        std::fs::write(dir.join("f"), "x").unwrap();
        git::run(&dir, &["add", "f"]).unwrap();
        git::commit(&dir, "first").unwrap();
        let author = git::run(&dir, &["log", "-1", "--format=%an <%ae>"]).unwrap();
        assert_eq!(author.trim(), "Ada Lovelace <ada@example.com>");

        reset_local(&dir).unwrap();
        let id = identity(&dir).unwrap();
        assert!(id.name.as_ref().is_none_or(|s| s.scope != "local"));
        assert!(id.email.as_ref().is_none_or(|s| s.scope != "local"));
        // Resetting twice is fine.
        reset_local(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_what_would_break_the_config_or_a_trailer() {
        let dir = repo("refuse");
        assert!(set(&dir, false, "", "a@x").is_err());
        assert!(set(&dir, false, "A <evil>", "a@x").is_err());
        assert!(set(&dir, false, "A\nB", "a@x").is_err());
        assert!(set(&dir, false, "A", "a b@x").is_err());
        assert!(set(&dir, false, "A", "--global").is_err());
        let bad = [Person {
            name: "A".into(),
            email: "a@x>\nSigned-off-by: B <b@x".into(),
        }];
        assert!(with_co_authors(&dir, "msg", &bad).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn adds_co_authors_after_existing_trailers_once() {
        let dir = repo("trailers");
        let ada = Person {
            name: "Ada".into(),
            email: "ada@x".into(),
        };
        let bob = Person {
            name: "Bob".into(),
            email: "bob@x".into(),
        };
        let out = with_co_authors(&dir, "fix it\n\nbody", &[ada.clone(), bob]).unwrap();
        assert_eq!(
            out,
            "fix it\n\nbody\n\nCo-authored-by: Ada <ada@x>\nCo-authored-by: Bob <bob@x>\n"
        );
        // Amending with the same co-author keeps one trailer.
        let again = with_co_authors(&dir, &out, &[ada]).unwrap();
        assert_eq!(again.matches("Co-authored-by: Ada").count(), 1);
        // Nothing to add leaves the message alone.
        assert_eq!(with_co_authors(&dir, "plain", &[]).unwrap(), "plain");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ranks_authors_by_commits_one_per_email() {
        let raw =
            "Ada\0ada@x\nBob\0bob@x\nada\0ADA@x\nBob\0bob@x\nBob\0bob@x\nbroken line\nCy\0cy@x\n";
        let people = rank_authors(raw);
        let names: Vec<_> = people.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Bob", "Ada", "Cy"]);
        assert_eq!(people[1].email, "ada@x");
    }

    #[test]
    fn no_authors_before_the_first_commit() {
        let dir = repo("unborn");
        assert!(recent_authors(&dir).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
