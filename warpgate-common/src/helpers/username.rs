use crate::{MaybeSecretRef, WarpgateError};

pub fn username_eq_ci(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Stands for the connecting user in a target's username and in its password's secret
/// reference field, so one target logs every user on with their own account.
pub const USER_PLACEHOLDER: &str = "{user}";

/// Fills in [`USER_PLACEHOLDER`] in `username` and in `password`'s reference field with the
/// Warpgate username up to any `@`: `jane.doe@example.com` logs on as `jane.doe`.
pub fn fill_in_user(
    username: &mut String,
    password: &mut MaybeSecretRef,
    warpgate_username: &str,
) -> Result<(), WarpgateError> {
    let field = match password {
        MaybeSecretRef::Reference(r) if r.field.contains(USER_PLACEHOLDER) => Some(&mut r.field),
        _ => None,
    };
    if field.is_none() && !username.contains(USER_PLACEHOLDER) {
        return Ok(());
    }

    let user = warpgate_username
        .split_once('@')
        .map_or(warpgate_username, |(local, _)| local);
    // It becomes an account name and a secret's field name: only characters that mean
    // the same in both.
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(WarpgateError::InvalidRequest(format!(
            "the username '{warpgate_username}' cannot be used to log on to this target"
        )));
    }

    if let Some(field) = field {
        *field = field.replace(USER_PLACEHOLDER, user);
    }
    *username = username.replace(USER_PLACEHOLDER, user);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecretRef;

    #[test]
    fn matches_regardless_of_case() {
        assert!(username_eq_ci("Alice", "alice"));
        assert!(username_eq_ci("ALICE", "alice"));
        assert!(username_eq_ci("alice", "alice"));
    }

    #[test]
    fn rejects_different_names() {
        assert!(!username_eq_ci("alice", "bob"));
    }

    fn reference(field: &str) -> MaybeSecretRef {
        MaybeSecretRef::Reference(SecretRef {
            backend: "vault".into(),
            mount: "secret".into(),
            path: "rdp/server".into(),
            field: field.into(),
        })
    }

    fn filled(
        username: &str,
        field: &str,
        user: &str,
    ) -> Result<(String, MaybeSecretRef), WarpgateError> {
        let (mut username, mut password) = (username.to_owned(), reference(field));
        fill_in_user(&mut username, &mut password, user)?;
        Ok((username, password))
    }

    #[test]
    fn fills_in_the_user_without_the_domain() {
        let (username, password) = filled("{user}", "{user}", "jane.doe@example.com").unwrap();
        assert_eq!(username, "jane.doe");
        assert_eq!(password, reference("jane.doe"));
    }

    #[test]
    fn leaves_a_target_without_the_placeholder_alone() {
        let (username, password) = filled("admin", "admin", "bad/name").unwrap();
        assert_eq!(username, "admin");
        assert_eq!(password, reference("admin"));
    }

    #[test]
    fn refuses_a_user_that_could_change_the_meaning() {
        for username in ["", "@example.com", "a/b", "a#b", "a\\b", "jane doe", "jäne"] {
            assert!(
                filled("{user}", "{user}", username).is_err(),
                "{username:?}"
            );
        }
    }
}
