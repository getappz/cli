#![allow(clippy::incompatible_msrv)]

// `insecure-fast-kdf` swaps the Argon2id defaults for the cheapest parameters
// Argon2 accepts so vault tests run in milliseconds. It exists for test builds
// only; refuse to compile a release binary with it on.
#[cfg(all(feature = "insecure-fast-kdf", not(debug_assertions)))]
compile_error!(
    "appz-vault feature `insecure-fast-kdf` is test-only and must not be enabled in a release build"
);

pub mod crypto;
pub mod error;
pub mod migrate;
pub mod paths;
pub mod session;
pub mod vault;

/// Env var that unlocks the vault non-interactively. Never forwarded to child
/// processes (see `command::DENIED_CHILD_ENV`).
pub const PASSPHRASE_ENV: &str = "APPZ_VAULT_PASSPHRASE";

pub use error::{VaultError, VaultResult};
pub use migrate::{
    merge_legacy_dev_vault_into_global, merge_vault_secrets_into,
    migrate_legacy_t3_state_vaults_to_global, migrate_legacy_t3_userdata_vault,
};
pub use vault::manager::{
    create_vault, get_secret_value, list_secret_names, open_vault, open_vault_with_dek,
    read_vault_body, remove_secret_value, secret_expiries, set_secret_expiry, set_secret_value,
    update_vault_body, write_vault_body, VaultPaths,
};
pub use vault::model::{ExpiryStatus, SecretEntry, SecretExpiry, VaultBody, VaultFile};
