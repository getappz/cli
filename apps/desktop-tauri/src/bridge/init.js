(() => {
  const I = window.__TAURI_INTERNALS__;
  const invoke = (cmd, args) => {
    if (!I || typeof I.invoke !== "function") {
      return Promise.reject(new Error(`Tauri bridge unavailable: ${cmd}`));
    }
    return I.invoke(cmd, args ?? {});
  };
  const listen = (event, handler) => {
    if (!I || typeof I.transformCallback !== "function") return () => {};
    const cb = I.transformCallback(handler);
    let id = null;
    void invoke("plugin:event|listen", {
      event,
      handler: cb,
      target: { kind: "Any" },
    }).then((value) => {
      id = value;
    });
    return () => {
      if (id !== null) void invoke("plugin:event|unlisten", { event, eventId: id });
      if (typeof I.unregisterCallback === "function") I.unregisterCallback(cb);
    };
  };
  const noop = () => () => {};
  const ua = navigator.userAgent;
  const rawPlatform =
    (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || ua;
  const clientPlatform = /Win/i.test(rawPlatform)
    ? "win32"
    : /Mac/i.test(rawPlatform)
      ? "darwin"
      : "linux";
  const wsl = Object.freeze({ available: false, enabled: false, distro: null, wslOnly: false });
  const appBranding = Object.freeze({
    baseName: "T3 Code",
    stageLabel: "Dev",
    displayName: "T3 Code (Dev)",
  });
  const preferredLanguages = Object.freeze(Array.from(navigator.languages || []));
  const emptyBootstraps = Object.freeze([]);
  let localEnvironmentEnabled = true;
  const cliState = Object.freeze({
    supported: false,
    installedPath: null,
    onPath: false,
    launcherPath: null,
  });
  const preview = {
    setForwardedShortcuts: () => invoke("bridge_preview_noop"),
    createTab: () => invoke("bridge_preview_noop"),
    closeTab: () => invoke("bridge_preview_noop"),
    registerWebview: () => invoke("bridge_preview_noop"),
    navigate: () => invoke("bridge_preview_noop"),
    goBack: () => invoke("bridge_preview_noop"),
    goForward: () => invoke("bridge_preview_noop"),
    refresh: () => invoke("bridge_preview_noop"),
    stopLoading: () => invoke("bridge_preview_noop"),
    zoomIn: () => invoke("bridge_preview_noop"),
    zoomOut: () => invoke("bridge_preview_noop"),
    resetZoom: () => invoke("bridge_preview_noop"),
    setZoomFactor: () => invoke("bridge_preview_noop"),
    hardReload: () => invoke("bridge_preview_noop"),
    setColorScheme: () => invoke("bridge_preview_noop"),
    setAudioMuted: () => invoke("bridge_preview_noop"),
    findInPage: () => invoke("bridge_preview_noop"),
    stopFindInPage: () => invoke("bridge_preview_noop"),
    setShown: () => invoke("bridge_preview_noop"),
    setCaptureDrawn: () => invoke("bridge_preview_noop"),
    openDevTools: () => invoke("bridge_preview_noop"),
    clearCookies: () => invoke("bridge_preview_noop"),
    clearCache: () => invoke("bridge_preview_noop"),
    getPreviewConfig: () => Promise.reject(new Error("preview webviews are not ported yet")),
    onTunnelAccessRequest: noop,
    resolveTunnelAccess: () => invoke("bridge_preview_noop"),
    onMouseEvent: noop,
    onPointerEvent: noop,
    onScrollEvent: noop,
    onFindResult: noop,
    onOpenLink: noop,
    onRecordingInput: noop,
    onTabState: noop,
    setAnnotationTheme: () => invoke("bridge_preview_noop"),
    setAnnotationSendEnabled: () => invoke("bridge_preview_noop"),
    pickElement: () => Promise.reject(new Error("preview webviews are not ported yet")),
    cancelPickElement: () => invoke("bridge_preview_noop"),
    captureScreenshot: () => Promise.reject(new Error("preview webviews are not ported yet")),
    revealArtifact: () => invoke("bridge_preview_noop"),
    copyArtifact: () => invoke("bridge_preview_noop"),
    startDisplayMediaCapture: () =>
      Promise.reject(new Error("preview webviews are not ported yet")),
    stopDisplayMediaCapture: () => invoke("bridge_preview_noop"),
    onAnnotationVoiceEvent: noop,
    startAnnotationVoice: () => invoke("bridge_preview_noop"),
    stopAnnotationVoice: () => invoke("bridge_preview_noop"),
    appleSpeech: {
      supportedLocales: () => Promise.resolve([]),
      prepare: () => Promise.reject(new Error("speech is not ported yet")),
      transcribe: () => Promise.reject(new Error("speech is not ported yet")),
    },
  };
  async function getDeliveredFiles(origin, threadId) {
    const local = window.__T3_NATIVE_SERVER__;
    if (!local || new URL(local).origin !== origin) throw new Error("Select a thread in the local environment.");
    const url = new URL("/api/delivered-files", local);
    url.searchParams.set("threadId", threadId);
    const bearer = await invoke("get_local_environment_bearer_token");
    const response = await fetch(url, { headers: { Authorization: `Bearer ${bearer}` }, redirect: "error" });
    if (!response.ok) throw new Error("Could not load delivered files.");
    return response.json();
  }

  async function saveDeliveredFile(file) {
    const bearer = await invoke("get_local_environment_bearer_token");
    const response = await fetch(file.downloadUrl, { headers: { Authorization: `Bearer ${bearer}` }, redirect: "error" });
    if (!response.ok) throw new Error("Could not download the delivered file.");
    const url = URL.createObjectURL(await response.blob());
    const link = document.createElement("a");
    link.href = url;
    link.download = file.name;
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  const bridge = {
    getDeliveredFiles,
    getAppBranding: () => appBranding,
    getDatabaseMigrationProgress: () => invoke("get_database_migration_progress"),
    getRelayTelemetryEnabled: () => null,
    getPathForFile: (file) => (file && typeof file.name === "string" ? file.name : ""),
    getClientPlatform: () => clientPlatform,
    restartAudioService: () => Promise.resolve(false),
    setNotificationBadge: (badge) => invoke("set_notification_badge", { badge }),
    onNotificationBadgeClear: (listener) => listen("desktop://notification-badge-clear", listener),
    onTrackpadScrollBegin: noop,
    onTrackpadScrollEnd: noop,
    revealWindow: () => invoke("reveal_window"),
    getSystemLocale: () => navigator.language || null,
    getPreferredSystemLanguages: () => preferredLanguages,
    getPrimaryPasteEnabled: () => true,
    getLocalEnvironmentBootstraps: () => window.__T3_BOOTSTRAPS__ || emptyBootstraps,
    getLocalEnvironmentEnabled: () => localEnvironmentEnabled,
    setLocalEnvironmentEnabled: (enabled) => {
      localEnvironmentEnabled = Boolean(enabled);
      return invoke("set_local_environment_enabled", { enabled: localEnvironmentEnabled });
    },
    getHostEnvironmentId: () => invoke("get_host_environment_id"),
    getLocalEnvironmentBearerToken: () => invoke("get_local_environment_bearer_token"),
    getClientSettings: () => invoke("get_client_settings"),
    setClientSettings: (settings) => invoke("set_client_settings", { settings }),
    getConnectionCatalog: () => invoke("get_connection_catalog"),
    setConnectionCatalog: (catalog, sshTunnelClaim) =>
      invoke("set_connection_catalog", {
        body: sshTunnelClaim === undefined ? catalog : { catalog, sshTunnelClaim },
      }),
    discoverSshHosts: () => Promise.resolve(emptyBootstraps),
    resolveSshHost: () => Promise.reject(new Error("ssh is not ported yet")),
    requestSnapShotPermissions: () => invoke("request_snap_shot_permissions"),
    getSnapShotState: () => invoke("get_snap_shot_state"),
    setupSnapShot: () => invoke("bridge_preview_noop"),
    previewSnapShotConfig: () => Promise.resolve(null),
    applySnapShotConfig: () => Promise.resolve({}),
    checkSnapShotShortcut: () => Promise.resolve({ available: false, reason: "unsupported" }),
    setSnapShotShortcutSuppressed: () => invoke("bridge_preview_noop"),
    listPendingSnapShots: () => Promise.resolve([]),
    readSnapShot: () => Promise.resolve(null),
    setSnapShotAnimationDestination: () => invoke("bridge_preview_noop"),
    dismissSnapShotAnimation: () => invoke("bridge_preview_noop"),
    acknowledgeSnapShot: () => invoke("bridge_preview_noop"),
    ensureSshEnvironment: () => Promise.reject(new Error("ssh is not ported yet")),
    releaseSshTunnelClaim: () => invoke("bridge_preview_noop"),
    disconnectSshEnvironment: () => invoke("bridge_preview_noop"),
    fetchSshEnvironmentDescriptor: () => Promise.reject(new Error("ssh is not ported yet")),
    bootstrapSshBearerSession: () => Promise.reject(new Error("ssh is not ported yet")),
    fetchSshSessionState: () => Promise.reject(new Error("ssh is not ported yet")),
    onSshPasswordPrompt: noop,
    onSshPasswordPromptSettled: noop,
    resolveSshPasswordPrompt: () => invoke("bridge_preview_noop"),
    getServerExposureState: () => invoke("get_server_exposure_state"),
    setServerExposureMode: () => invoke("get_server_exposure_state"),
    setTailscaleServeEnabled: () => invoke("get_server_exposure_state"),
    getAdvertisedEndpoints: () => Promise.resolve(emptyBootstraps),
    getWslState: () => Promise.resolve(wsl),
    setWslBackendEnabled: (enabled) => Promise.resolve({ ...wsl, enabled }),
    setWslDistro: (distro) => Promise.resolve({ ...wsl, distro }),
    setWslOnly: (wslOnly) => Promise.resolve({ ...wsl, wslOnly }),
    pickFolder: (options) => invoke("pick_folder", { options }),
    toLocalBackendPath: () => Promise.resolve(null),
    pickProjectFavicon: (initialPath) => invoke("pick_project_favicon", { initialPath }),
    pickThemeFiles: () => invoke("pick_theme_files"),
    setTheme: () => Promise.resolve(),
    showContextMenu: (items, position, source) =>
      invoke("show_context_menu", { items, position, source }),
    receiveProviderAuthCallback: () => Promise.reject(new Error("auth callback not ported yet")),
    cancelProviderAuthCallback: () => invoke("bridge_preview_noop"),
    startFileDrag: () => Promise.resolve(false),
    openExternal: (url) => invoke("open_external", { url }),
    readMedia: (url) => invoke("read_media", { url }),
    openSystemSettings: (pane) => invoke("open_system_settings", { pane }),
    checkSystemPermission: () => Promise.resolve(false),
    probeRemoteEditors: () => invoke("probe_remote_editors"),
    pasteAsText: () => invoke("paste_as_text"),
    onMenuAction: (listener) => listen("desktop://menu-action", listener),
    onSnapShotEvent: noop,
    onQuitShortcut: noop,
    getWindowFullscreenState: () => Boolean(document.fullscreenElement),
    onWindowFullscreenStateChange: (listener) => {
      const handler = () => listener(Boolean(document.fullscreenElement));
      document.addEventListener("fullscreenchange", handler);
      return () => document.removeEventListener("fullscreenchange", handler);
    },
    getWindowZoomFactor: () => 1,
    getUpdateState: () => invoke("get_update_state"),
    setUpdateChannel: (channel, minimumVersion) =>
      invoke("set_update_channel", { channel, minimumVersion }),
    checkForUpdate: () => invoke("check_for_update"),
    downloadUpdate: () => invoke("download_update"),
    installUpdate: (expectedVersion) => invoke("install_update", { expectedVersion }),
    onUpdateState: (listener) => listen("desktop://update-state", listener),
    cliCommand: {
      getState: () => Promise.resolve(cliState),
      install: () => Promise.resolve(cliState),
      uninstall: () => Promise.resolve(cliState),
      addToPath: () => Promise.resolve(cliState),
    },
    webLinks: {
      setReady: () => Promise.resolve(),
      onOpen: (listener) => listen("desktop://web-link-open", listener),
    },
    appActivation: {
      setReady: (ready) => invoke("activation_set_ready", { ready }),
      complete: (response) => invoke("activation_complete", { response }),
      onRequest: (listener) => listen("desktop://app-activation-request", listener),
    },
    preview,
  };
  Object.defineProperty(window, "desktopBridge", { value: bridge, configurable: true });

  if (window.__T3_NATIVE_SERVER__ && window.location) {
    document.addEventListener("DOMContentLoaded", () => {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = "Delivered files";
      button.hidden = true;
      button.style.cssText = "position:fixed;right:16px;bottom:16px;z-index:40;padding:6px 12px;border:1px solid var(--border);border-radius:8px;background:var(--background);color:var(--foreground)";
      const dialog = document.createElement("dialog");
      dialog.setAttribute("aria-label", "Delivered files");
      dialog.style.cssText = "position:fixed;inset:0;margin:auto;width:min(480px,90vw);max-height:75vh;padding:20px;border:1px solid var(--border);border-radius:12px;background:var(--background);color:var(--foreground)";
      const header = document.createElement("div");
      header.style.cssText = "display:flex;justify-content:space-between;align-items:center;margin-bottom:12px";
      const title = document.createElement("h2");
      title.textContent = "Delivered files";
      const close = document.createElement("button");
      close.type = "button";
      close.textContent = "Close";
      close.onclick = () => dialog.close();
      header.append(title, close);
      const body = document.createElement("div");
      body.setAttribute("aria-live", "polite");
      dialog.append(header, body);
      document.body.append(button, dialog);

      let environmentId;
      const selected = () => {
        const route = /^\/threads\/([^/]+)\/([^/]+)\/?$/.exec(window.location.pathname)
          ?? /^#\/(?:threads\/)?([^/]+)\/([^/]+)\/?$/.exec(window.location.hash);
        return route && route[1] === encodeURIComponent(environmentId) ? route : null;
      };
      const sync = () => {
        button.hidden = !selected();
        if (dialog.open) dialog.close();
      };
      window.addEventListener("popstate", sync);
      window.addEventListener("hashchange", sync);
      window.navigation?.addEventListener("currententrychange", sync);
      void fetch("/.well-known/t3/environment", { redirect: "error" })
        .then((response) => response.ok ? response.json() : null)
        .then((descriptor) => {
          environmentId = descriptor?.environmentId;
          sync();
        }).catch(() => {});
      button.onclick = async () => {
        const route = selected();
        if (!route) return;
        const path = window.location.href;
        body.textContent = "Loading…";
        dialog.showModal();
        try {
          const { files } = await getDeliveredFiles(window.location.origin, decodeURIComponent(route[2]));
          if (!dialog.open || window.location.href !== path) return;
          body.textContent = files.length ? "" : "No files have been delivered in this thread.";
          const groups = new Map();
          for (const file of files) {
            let list = groups.get(file.runId);
            if (!list) {
              const heading = document.createElement("h3");
              heading.textContent = `Turn ${file.runOrdinal}`;
              list = document.createElement("ul");
              list.style.cssText = "padding:4px 0 12px;overflow-wrap:anywhere";
              groups.set(file.runId, list);
              body.append(heading, list);
            }
            const row = document.createElement("li");
            const link = document.createElement("a");
            link.textContent = file.name;
            if (file.downloadUrl?.startsWith("/api/assets/")) {
              link.href = file.downloadUrl;
              link.download = file.name;
              link.style.textDecoration = "underline";
              row.append(link);
            } else if (file.downloadUrl?.startsWith("/api/delivered-files/download?")) {
              link.href = file.downloadUrl;
              link.style.textDecoration = "underline";
              link.onclick = (event) => {
                event.preventDefault();
                void saveDeliveredFile(file).catch((error) => { row.textContent = error.message; });
              };
              row.append(link);
            } else {
              row.textContent = `${file.name} (unavailable)`;
            }
            list.append(row);
          }
        } catch (error) {
          body.textContent = error.message;
        }
      };
    }, { once: true });
  }
})();
