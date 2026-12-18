use warpgate_common::helpers::username::fill_in_user;
use warpgate_common::{RdpTargetAuth, TargetRdpOptions, WarpgateError};

/// The target's options with `{user}` filled in, see [`fill_in_user`].
pub(super) fn for_user(
    mut options: TargetRdpOptions,
    username: &str,
) -> Result<TargetRdpOptions, WarpgateError> {
    let RdpTargetAuth::Password(auth) = &mut options.auth;
    fill_in_user(&mut options.username, &mut auth.password, username)?;
    Ok(options)
}
