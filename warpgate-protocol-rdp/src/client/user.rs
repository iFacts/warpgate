use warpgate_common::{MaybeSecretRef, RdpTargetAuth, TargetRdpOptions, WarpgateError};

/// Stands for the connecting user in a target's username and in its password's secret
/// reference field, so one target logs every user on with their own account.
const PLACEHOLDER: &str = "{user}";

/// The target's options with [`PLACEHOLDER`] filled in for `username`, the Warpgate username up
/// to any `@`: `jane.doe@example.com` logs on as `jane.doe`.
pub(super) fn for_user(
    mut options: TargetRdpOptions,
    username: &str,
) -> Result<TargetRdpOptions, WarpgateError> {
    let RdpTargetAuth::Password(auth) = &mut options.auth;
    let field = match &mut auth.password {
        MaybeSecretRef::Reference(r) if r.field.contains(PLACEHOLDER) => Some(&mut r.field),
        _ => None,
    };
    if field.is_none() && !options.username.contains(PLACEHOLDER) {
        return Ok(options);
    }

    let user = username
        .split_once('@')
        .map_or(username, |(local, _)| local);
    // It becomes a Windows account name and a secret's field name: only characters that mean
    // the same in both.
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(WarpgateError::InvalidRequest(format!(
            "the username '{username}' cannot be used to log on to this target"
        )));
    }

    if let Some(field) = field {
        *field = field.replace(PLACEHOLDER, user);
    }
    options.username = options.username.replace(PLACEHOLDER, user);
    Ok(options)
}

#[cfg(test)]
mod tests {
    use warpgate_common::{RdpTargetPasswordAuth, SecretRef};

    use super::*;

    fn target(username: &str, field: &str) -> TargetRdpOptions {
        let mut options: TargetRdpOptions = serde_json::from_str("{}").unwrap();
        options.username = username.into();
        options.auth = RdpTargetAuth::Password(RdpTargetPasswordAuth {
            password: MaybeSecretRef::Reference(SecretRef {
                backend: "vault".into(),
                mount: "secret".into(),
                path: "rdp/server".into(),
                field: field.into(),
            }),
        });
        options
    }

    fn field(options: &TargetRdpOptions) -> &str {
        let RdpTargetAuth::Password(auth) = &options.auth;
        let MaybeSecretRef::Reference(r) = &auth.password else {
            panic!("not a reference")
        };
        &r.field
    }

    #[test]
    fn fills_in_the_user_without_the_domain() {
        let options = for_user(target("{user}", "{user}"), "jane.doe@example.com").unwrap();
        assert_eq!(options.username, "jane.doe");
        assert_eq!(field(&options), "jane.doe");
    }

    #[test]
    fn leaves_a_target_without_the_placeholder_alone() {
        let options = for_user(target("admin", "admin"), "bad/name").unwrap();
        assert_eq!(options, target("admin", "admin"));
    }

    #[test]
    fn refuses_a_user_that_could_change_the_meaning() {
        for username in ["", "@example.com", "a/b", "a#b", "a\\b", "jane doe", "jäne"] {
            assert!(
                for_user(target("{user}", "{user}"), username).is_err(),
                "{username:?}"
            );
        }
    }
}
