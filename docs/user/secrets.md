# Secrets

Store reusable credentials in T3 Code Vault or 1Password. Agents can also request one-off secrets in a private card.

> Note: **Settings → Secrets** depends on the server’s build and version. In-thread secret request cards from agents work everywhere.

## Set up T3 Code Vault

1. Open **Settings → Secrets** for the environment where your agents run.
2. Create the vault with a recovery passphrase of at least 12 characters. Save the passphrase somewhere you can access if you move the vault or reset the OS keyring.
3. Add a named credential. In a credential field or a private agent secret card, select **T3 Code Vault** and enter its reference, for example `vault://deploy-token`.

The server stores encrypted values in its data directory. It keeps the unlock key in the server account’s Windows Credential Manager, macOS Keychain, or Linux Secret Service. A headless Linux host needs a working Secret Service session for that account. If the keyring becomes unavailable, unlock it and re-enter the recovery passphrase when prompted.

The server’s OS account is the vault’s security boundary. Code running with that account’s keyring access can read its unlocked vault.

Desktop installers and CLI archives include the native vault helper. For a source build, run `cargo build --release --locked --manifest-path native/vault/Cargo.toml`. For a standalone Node server installed separately, set `T3CODE_VAULT_PATH` to the absolute path of the matching helper binary.

## Connect 1Password

Install and sign in to the [1Password CLI](https://developer.1password.com/docs/cli/) (`op`) on the **T3 Code server machine**. On headless or remote servers, use a [1Password service account](./secrets-1password-service-account.md) or [1Password Connect](./secrets-1password-connect.md) so `op` doesn't wait for desktop approval.

1. Open **Settings → Secrets → Add provider** (configured per environment).
2. Enter a name and the 1Password account shorthand, sign-in address (without `https://`), or ID from `op account list`.

## Use secret references

Credential fields in Settings (provider env vars, source control tokens, usage keys, device host tokens) include a source picker: choose **Value** for a literal value or select your 1Password provider and paste a reference like `op://vault/item/field`.

- Click the check button to verify a reference immediately.
- T3 Code reads secrets on demand (e.g. when starting a provider). If 1Password is locked, unlock it on the server and click **Refresh** in **Settings → Providers**.
- Removing a secret provider clears fields referencing it in T3 Code without touching 1Password.

## When an agent asks for a secret

When an agent calls `request_secret`, T3 Code displays a private card in the thread (web, desktop, and mobile) instead of asking you to paste into chat.

- Enter a value (or pick a vault reference if configured and permitted) and click **Save securely**, or **Decline**.
- Values never appear in conversation history. For T3 tools, the secret is passed directly without exposing it to the agent; for shell commands, the card tells you that the value is written to a private temporary file readable by the agent's commands for ~24 hours.
