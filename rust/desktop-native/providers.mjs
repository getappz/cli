import * as NodeCrypto from "node:crypto";
import { getProviderClient } from "../../packages/client-runtime/src/providerClients.ts";
import {
  AuthOrchestrationReadScope,
  AuthProvidersManageScope,
} from "../../packages/contracts/src/auth.ts";
import { resolveProviderInstanceEnabled } from "../../packages/contracts/src/settings.ts";

const slug = /^[a-zA-Z][a-zA-Z0-9_-]{0,63}$/u;
const activeInstall = new Set(["downloading", "extracting", "verifying"]);
const activeAuth = new Set(["starting", "waiting", "verifying"]);
class ProviderRequestError extends Error {}

function clean(value, max = 1024) {
  return typeof value === "string" ? value.trim().slice(0, max) : "";
}

function signInUrl(value) {
  try {
    const url = new URL(value);
    return (url.protocol === "https:" || url.protocol === "http:") && !url.username && !url.password
      ? url.href
      : null;
  } catch {
    return null;
  }
}

function publicProvider(config, instanceId) {
  const provider = config.providers?.find((item) => item.instanceId === instanceId);
  const instance = Object.hasOwn(config.settings?.providerInstances ?? {}, instanceId)
    ? config.settings.providerInstances[instanceId]
    : undefined;
  if (!provider && !instance) return null;
  const driver = provider?.driver ?? instance.driver;
  const enabled = instance ? resolveProviderInstanceEnabled(instance) : provider.enabled;
  const fields = {
    driver,
    label: clean(instance?.displayName, 255),
    enabled,
    binaryPath:
      Object.hasOwn(getProviderClient(driver)?.settingsSchema.fields ?? {}, "binaryPath") ||
      typeof instance?.config?.binaryPath === "string"
        ? clean(instance?.config?.binaryPath, 4096)
        : null,
  };
  const policy = config.managedPolicy?.limits?.providers?.allowedDrivers;
  const allowed = Array.isArray(policy) ? policy.includes(driver) : true;
  const auth = provider?.auth;
  return {
    ...fields,
    instanceId,
    displayName: fields.label || clean(provider?.displayName, 255) || driver,
    version: clean(provider?.installedVersion ?? provider?.version, 128),
    revision: NodeCrypto.createHash("sha256").update(JSON.stringify(fields)).digest("hex"),
    allowed,
    configured: Boolean(instance),
    status: !allowed ? "blocked" : (provider?.status ?? "checking"),
    installed: provider?.installed === true,
    unavailable: provider?.availability === "unavailable",
    authStatus: auth?.status ?? "unknown",
    authMethod: clean(auth?.label ?? auth?.type, 128),
    installAdvertised: typeof provider?.setup?.canInstall === "boolean",
    canInstall: provider?.setup?.canInstall === true,
    canAuthenticate: provider?.setup?.canAuthenticate === true,
    canLogout: auth?.canLogout ?? provider?.setup?.canAuthenticate === true,
    documentationUrl: signInUrl(provider?.setup?.documentationUrl),
    modelCount: provider?.models?.length ?? 0,
    checkedAt: clean(provider?.checkedAt, 40),
  };
}

export function providerSettingsSnapshot(config, permissions) {
  const ids = new Set([
    ...Object.keys(config.settings?.providerInstances ?? {}),
    ...(config.providers ?? []).map((provider) => provider.instanceId),
  ]);
  return {
    canManage: permissions.has(AuthProvidersManageScope),
    rows: [...ids]
      .map((id) => publicProvider(config, id))
      .filter(Boolean)
      .toSorted((a, b) => a.displayName.localeCompare(b.displayName)),
  };
}

function publicInstall(state) {
  return {
    phase: state.phase,
    operationId: state.operationId,
    downloadedBytes: state.downloadedBytes,
    totalBytes: state.totalBytes,
    installedVersion: state.installedVersion,
    canRemove: state.canRemove,
  };
}

function publicAuth(state) {
  const interaction = state.interaction;
  return {
    phase: state.phase,
    flowId: state.flowId,
    authorizationUrl: signInUrl(state.authorizationUrl),
    methods: state.methods?.map(({ id, name, type, canRemove }) => ({ id, name, type, canRemove })),
    interaction:
      interaction?.type === "browser" || interaction?.type === "deviceCode"
        ? { ...interaction, url: signInUrl(interaction.url) }
        : interaction,
  };
}

function required(condition, message = "This provider action is unavailable.") {
  if (!condition) throw new ProviderRequestError(message);
}

function configFields(input, row, current) {
  const next = { ...(current ?? { driver: row.driver }) };
  required(typeof input.enabled === "boolean", "Review the enabled setting.");
  required(
    typeof input.label === "string" && input.label.length <= 255,
    "Enter a shorter display name.",
  );
  if (input.label.trim()) next.displayName = input.label.trim();
  else delete next.displayName;
  next.enabled = input.enabled;
  if (typeof next.config?.enabled === "boolean")
    next.config = { ...next.config, enabled: input.enabled };
  if (input.binaryPath !== undefined) {
    required(row.binaryPath !== null);
    required(typeof input.binaryPath === "string" && input.binaryPath.length <= 4096);
    next.config = { ...next.config };
    if (input.binaryPath.trim()) next.config.binaryPath = input.binaryPath.trim();
    else delete next.config.binaryPath;
  }
  return next;
}

function authResponse(state, request) {
  const challenge = state?.interaction;
  const response = request.response;
  required(
    activeAuth.has(state?.phase) &&
      state.flowId === request.flowId &&
      challenge?.id === request.interactionId,
    "The sign-in prompt changed. Review the current prompt.",
  );
  required(response?.type === challenge.type);
  switch (challenge.type) {
    case "browser":
      required(challenge.requiresConsent && ["accept", "decline"].includes(response.action));
      return { type: "browser", action: response.action };
    case "credentials": {
      const values = challenge.fields.map(({ name }) => {
        const value = Object.hasOwn(response.values ?? {}, name) ? response.values[name] : null;
        required(
          typeof value === "string" && value.length > 0 && value.length <= 16_384,
          "Fill in each credential field.",
        );
        return [name, value];
      });
      return { type: "credentials", values: Object.fromEntries(values) };
    }
    case "terminal":
      required(typeof response.data === "string" && response.data.length <= 4096);
      return {
        type: "terminal",
        data: response.data,
        ...(response.binary === true ? { binary: true } : {}),
      };
    default:
      throw new ProviderRequestError("The provider does not accept data for this sign-in prompt.");
  }
}

export function providerSettingsService(rpc, permissions, publish) {
  const canRead = permissions.has(AuthOrchestrationReadScope);
  const canManage = permissions.has(AuthProvidersManageScope);
  let config;
  let watch;
  let working = false;
  let subscription;
  let closed = false;

  function stopProviderWatch() {
    watch?.abort.abort();
    watch = undefined;
  }

  function close() {
    closed = true;
    stopProviderWatch();
    subscription?.abort();
    subscription = undefined;
    config = undefined;
  }

  function observeConfig(requestId) {
    if (subscription || closed) return;
    const controller = new AbortController();
    subscription = controller;
    void rpc(
      "subscribeServerConfig",
      {
        omitKeybindings: true,
        workspaceSnapshotsOnDemand: true,
        providerCatalogsOnDemand: true,
      },
      (item) => {
        if (closed || controller.signal.aborted) return;
        switch (item.type) {
          case "snapshot":
            config = item.config;
            break;
          case "providerStatuses":
            config = { ...config, providers: item.payload.providers };
            break;
          case "settingsUpdated":
            config = { ...config, settings: item.payload.settings };
            break;
          default:
            return;
        }
        publish({
          kind: "snapshot",
          requestId,
          snapshot: providerSettingsSnapshot(config, permissions),
        });
      },
      controller.signal,
    ).catch(() => {
      if (subscription === controller) subscription = undefined;
      if (!closed)
        publish({
          kind: "snapshot",
          requestId,
          error: "Provider status stream disconnected. Refresh to retry.",
        });
    });
  }

  function notify(kind, value, captured) {
    if (watch !== captured || captured.abort.signal.aborted) return;
    captured[kind] = value;
    publish({
      kind,
      requestId: captured.requestId,
      instanceId: captured.instanceId,
      state: kind === "install" ? publicInstall(value) : publicAuth(value),
    });
  }

  function observe(input, row) {
    stopProviderWatch();
    const current = {
      abort: new AbortController(),
      requestId: input.requestId,
      instanceId: row.instanceId,
    };
    watch = current;
    const subscribe = (kind, method) => {
      void rpc(
        method,
        { instanceId: row.instanceId },
        (value) => notify(kind, value, current),
        current.abort.signal,
      ).catch(() => {
        if (watch === current && !current.abort.signal.aborted)
          publish({
            kind,
            requestId: current.requestId,
            instanceId: current.instanceId,
            error:
              kind === "install"
                ? "Could not read installation state."
                : "Could not read sign-in state.",
          });
      });
    };
    if (row.allowed && row.installAdvertised) subscribe("install", "provider.install.subscribe");
    if (row.allowed && canManage && (row.canAuthenticate || row.canLogout))
      subscribe("auth", "provider.auth.subscribe");
  }

  async function execute(input) {
    const { action, instanceId } = input;
    if (action === "refresh") {
      await rpc("server.refreshProviders", { refreshModels: true, reloadSecrets: true });
    }
    if (action === "read" || action === "refresh" || !config) {
      config = await rpc("server.getConfig", {});
    }
    if (action === "read" || action === "refresh") {
      observeConfig(input.requestId);
      return providerSettingsSnapshot(config, permissions);
    }
    required(
      typeof instanceId === "string" && slug.test(instanceId),
      "Choose a configured provider.",
    );
    if (action !== "watch") {
      required(canManage, "Provider changes require providers:manage permission.");
      config = await rpc("server.getConfig", {});
    }
    const row = publicProvider(config, instanceId);
    required(row, "That provider instance is unavailable.");
    if (action === "watch") {
      observe(input, row);
      return undefined;
    }
    required(row.allowed, "This provider is restricted by the environment policy.");
    if (action === "save") {
      required(
        input.revision === row.revision,
        "Provider settings changed. Refresh before saving.",
      );
      await rpc("server.updateSettings", {
        patch: {},
        providerInstanceMutation: {
          operation: "upsert",
          instanceId,
          instance: configFields(input, row, config.settings?.providerInstances?.[instanceId]),
        },
      });
      config = await rpc("server.getConfig", {});
      return providerSettingsSnapshot(config, permissions);
    }
    const current = watch;
    required(current?.instanceId === instanceId, "Select the provider again.");
    const setup = current.install;
    const auth = current.auth;
    let invoke;
    let kind = "install";
    switch (action) {
      case "install":
        required(
          row.canInstall &&
            row.enabled &&
            setup &&
            !activeInstall.has(setup.phase) &&
            !activeAuth.has(auth?.phase),
        );
        invoke = ["provider.install.start", { instanceId }];
        break;
      case "cancelInstall":
        required(
          activeInstall.has(setup?.phase) &&
            setup.operationId &&
            setup.operationId === input.operationId,
        );
        invoke = ["provider.install.cancel", { instanceId, operationId: setup.operationId }];
        break;
      case "removeInstall":
        required(
          setup?.canRemove &&
            input.confirmed === true &&
            !activeInstall.has(setup.phase) &&
            !activeAuth.has(auth?.phase),
        );
        invoke = ["provider.install.remove", { instanceId }];
        break;
      case "signIn":
        kind = "auth";
        required(
          row.canAuthenticate &&
            row.enabled &&
            row.installed &&
            auth &&
            !activeAuth.has(auth.phase) &&
            !activeInstall.has(setup?.phase) &&
            (!auth.methods || auth.methods.length > 0),
        );
        required(
          input.methodId === undefined ||
            auth.methods?.some((method) => method.id === input.methodId),
        );
        invoke = [
          "provider.auth.start",
          { instanceId, ...(input.methodId ? { methodId: input.methodId } : {}) },
        ];
        break;
      case "answer":
        kind = "auth";
        invoke = [
          "provider.auth.respond",
          {
            instanceId,
            flowId: input.flowId,
            interactionId: input.interactionId,
            response: authResponse(auth, input),
          },
        ];
        break;
      case "complete":
        kind = "auth";
        required(
          activeAuth.has(auth?.phase) &&
            auth.flowId === input.flowId &&
            auth.interaction?.type === "browser" &&
            auth.interaction.acceptsCallback &&
            typeof input.callbackUrl === "string" &&
            input.callbackUrl.trim().length > 0 &&
            input.callbackUrl.length <= 16_384,
        );
        invoke = [
          "provider.auth.complete",
          { instanceId, flowId: auth.flowId, callbackUrl: input.callbackUrl.trim() },
        ];
        break;
      case "cancelSignIn":
        kind = "auth";
        required(activeAuth.has(auth?.phase) && auth.flowId && auth.flowId === input.flowId);
        invoke = ["provider.auth.cancel", { instanceId, flowId: auth.flowId }];
        break;
      case "signOut":
        kind = "auth";
        required(
          row.canLogout &&
            auth &&
            !activeAuth.has(auth.phase) &&
            input.confirmed === true &&
            (row.authStatus === "authenticated" || auth.phase === "succeeded"),
        );
        invoke = ["provider.auth.logout", { instanceId }];
        break;
      default:
        throw new ProviderRequestError("Unknown provider action.");
    }
    const previous = current[kind];
    const state = await rpc(...invoke);
    if (current[kind] === previous) notify(kind, state, current);
    return undefined;
  }

  async function handle(input) {
    if (closed) return;
    const requestId = input?.requestId;
    if (typeof requestId !== "string" || !/^[\w-]{1,128}$/u.test(requestId)) return;
    const reply = (result) => {
      if (!closed) publish({ kind: "reply", requestId, ...result });
    };
    if (!canRead)
      return reply({ error: "Provider status requires orchestration:read permission." });
    if (working) return reply({ error: "Wait for the current provider request to finish." });
    working = true;
    try {
      // Keep RPC error details out of the bridge result because they may echo settings or sign-in data.
      const snapshot = await execute(input);
      reply(snapshot ? { snapshot } : {});
    } catch (error) {
      reply({
        error:
          error instanceof ProviderRequestError
            ? error.message
            : "Could not finish the provider request. Review provider status and try again.",
      });
    } finally {
      working = false;
    }
  }

  return { handle, close };
}
