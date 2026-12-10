import { useAtomRefresh, useAtomValue } from "@effect/atom-react";
import type { EnvironmentId, VaultOperation } from "@t3tools/contracts";
import { AsyncResult } from "effect/reactivity";
import { useState } from "react";
import { T, useGT } from "gt-react";

import { serverEnvironment } from "../../state/server";
import { useAtomCommand } from "../../state/use-atom-command";
import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { SecretInput } from "./SecretInput";
import { SettingsRow, SettingsSection } from "./settingsLayout";

export function VaultSettings({ environmentId }: { readonly environmentId: EnvironmentId }) {
  const gt = useGT();
  const command = useAtomCommand(serverEnvironment.manageVault, {
    reportFailure: false,
    reportDefect: false,
  });
  const statusAtom = serverEnvironment.vaultStatus({ environmentId, input: {} });
  const statusResult = useAtomValue(statusAtom);
  const status = AsyncResult.getOrElse(statusResult, () => null);
  const refreshStatus = useAtomRefresh(statusAtom);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [name, setName] = useState("");
  const [secret, setSecret] = useState("");
  const [confirmation, setConfirmation] = useState("");

  async function perform(input: VaultOperation) {
    const response = await command({ environmentId, input });
    if (response._tag !== "Success") {
      setMessage(gt`Vault operation failed.`);
      return;
    }
    if (response.value.status === "error") {
      if (input.action === "create") refreshStatus();
      setMessage(response.value.message);
      return;
    }
    refreshStatus();
    if (input.action === "set") setName("");
  }

  async function send(input: VaultOperation) {
    setBusy(true);
    setMessage("");
    // React Compiler does not support `try`/`finally` without `catch`.
    await perform(input).finally(() => setBusy(false));
  }

  const ready = status?.status === "ready";
  const creating = status?.status === "missing";
  const locked = status?.status === "locked";
  const canSubmit = ready
    ? /^[A-Za-z0-9._-]{1,128}$/.test(name) && secret.trim().length > 0
    : secret.trim().length > 0 &&
      (!creating || (Array.from(secret).length >= 12 && secret === confirmation));

  return (
    <SettingsSection title={gt`Appz Studio Vault`}>
      <SettingsRow
        title={ready ? gt`Vault unlocked` : locked ? gt`Vault locked` : gt`Built-in vault`}
        description={
          creating
            ? gt`Choose a recovery passphrase of at least 12 characters. The server’s OS keyring keeps the vault unlocked across restarts.`
            : locked
              ? gt`Enter your recovery passphrase to restore access through the server’s OS keyring.`
              : ready
                ? gt`Save a named credential, then select Appz Studio Vault as its source in a credential field.`
                : status?.status === "unavailable"
                  ? gt`The vault helper is unavailable on this server.`
                  : undefined
        }
        control={
          <Button
            size="xs"
            variant="outline"
            disabled={busy || statusResult.waiting}
            onClick={refreshStatus}
          >
            <T>Refresh</T>
          </Button>
        }
      />
      {ready || creating || locked ? (
        <form
          className="flex flex-wrap items-center gap-2 px-4 py-3"
          onSubmit={(event) => {
            event.preventDefault();
            if (busy || !canSubmit) return;
            const input: VaultOperation = ready
              ? { action: "set", name, value: secret }
              : { action: creating ? "create" : "unlock", passphrase: secret };
            setSecret("");
            setConfirmation("");
            void send(input);
          }}
        >
          {ready ? (
            <Input
              className="min-w-40 flex-1"
              aria-label={gt`Secret name`}
              placeholder={gt`Secret name`}
              maxLength={128}
              value={name}
              onChange={(event) => setName(event.currentTarget.value)}
            />
          ) : null}
          <SecretInput
            key={ready ? "value" : "passphrase"}
            className="min-w-40 flex-1"
            aria-label={ready ? gt`Secret value` : gt`Recovery passphrase`}
            placeholder={ready ? gt`Secret value` : gt`Recovery passphrase`}
            maxLength={ready ? 16_384 : 1024}
            value={secret}
            onChange={(event) => setSecret(event.currentTarget.value)}
          />
          {creating ? (
            <SecretInput
              className="min-w-40 flex-1"
              aria-label={gt`Confirm recovery passphrase`}
              placeholder={gt`Confirm recovery passphrase`}
              maxLength={1024}
              value={confirmation}
              onChange={(event) => setConfirmation(event.currentTarget.value)}
            />
          ) : null}
          <Button type="submit" size="sm" disabled={busy || !canSubmit}>
            {ready ? <T>Save secret</T> : creating ? <T>Create vault</T> : <T>Unlock vault</T>}
          </Button>
        </form>
      ) : null}
      {message || status?.status === "error" || statusResult._tag === "Failure" ? (
        <p className="px-4 py-2 text-sm text-destructive" role="alert">
          {message || (status?.status === "error" ? status.message : gt`Vault operation failed.`)}
        </p>
      ) : null}
      {ready
        ? status.names.map((entry) => (
            <SettingsRow
              key={entry}
              title={<code>vault://{entry}</code>}
              control={
                <div className="flex gap-2">
                  <Button
                    size="xs"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => {
                      setName(entry);
                      setSecret("");
                    }}
                  >
                    <T>Replace</T>
                  </Button>
                  <Button
                    size="xs"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => {
                      if (
                        window.confirm(gt`Remove this secret? References to it will stop working.`)
                      ) {
                        void send({ action: "remove", name: entry });
                      }
                    }}
                  >
                    <T>Remove</T>
                  </Button>
                </div>
              }
            />
          ))
        : null}
    </SettingsSection>
  );
}
