import { EnvironmentId } from "@t3tools/contracts";
import { expect, it, vi } from "vite-plus/test";
import { userEvent } from "vite-plus/test/browser";

import { render } from "../../../test/render";
import { VaultSettings } from "./VaultSettings";

const command = vi.hoisted(() => vi.fn());

vi.mock("../../state/use-atom-command", () => ({
  useAtomCommand: () => command,
}));

vi.mock("../../state/server", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../state/server")>();
  const { AsyncResult, Atom } = await import("effect/reactivity");
  const vaultStatus = Atom.make(AsyncResult.success({ status: "missing" as const }));
  return {
    ...actual,
    serverEnvironment: { ...actual.serverEnvironment, vaultStatus: () => vaultStatus },
  };
});

it("requires matching recovery passphrases before creating the vault", async () => {
  command.mockResolvedValue({ _tag: "Success", value: { status: "ready", names: [] } });
  const environmentId = EnvironmentId.make("vault-test");
  await using screen = await render(<VaultSettings environmentId={environmentId} />);
  const passphrase = "test-only recovery passphrase";
  const confirmation = screen.getByLabelText("Confirm recovery passphrase");
  const create = screen.getByRole("button", { name: "Create vault" });

  await userEvent.type(screen.getByLabelText("Recovery passphrase", { exact: true }), passphrase);
  await userEvent.type(confirmation, "different passphrase");
  await expect.element(create).toBeDisabled();

  await userEvent.clear(confirmation);
  await userEvent.type(confirmation, passphrase);
  await userEvent.click(create);
  expect(command).toHaveBeenCalledExactlyOnceWith({
    environmentId,
    input: { action: "create", passphrase },
  });
  await expect.element(confirmation).toHaveValue("");
});
