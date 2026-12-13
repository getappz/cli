(() => {
  const I = window.__TAURI_INTERNALS__;
  const previewByWebContentsId = new Map();
  window.__T3_PREVIEW_BY_ID__ = previewByWebContentsId;
  if (
    typeof HTMLElement !== "undefined" &&
    globalThis.customElements &&
    !customElements.get("t3-preview-webview")
  ) {
    class T3PreviewWebview extends HTMLElement {
      constructor() {
        super();
        this._src = "about:blank";
        this._id = Math.floor(Math.random() * 1000000000) + 1;
        this._ro = null;
      }
      connectedCallback() {
        this.style.display = "block";
        previewByWebContentsId.set(this._id, this);
        const sendBounds = () => {
          const r = this.getBoundingClientRect();
          const visible =
            this.isConnected &&
            this.getAttribute("aria-hidden") !== "true" &&
            r.width > 1 &&
            r.height > 1;
          void invoke("preview_set_bounds_by_webcontents", {
            webContentsId: this._id,
            bounds: { x: r.left, y: r.top, width: r.width, height: r.height, visible },
          });
        };
        if (typeof ResizeObserver !== "undefined") {
          this._ro = new ResizeObserver(sendBounds);
          this._ro.observe(this);
        }
        this._observer = new MutationObserver(sendBounds);
        this._observer.observe(this, {
          attributes: true,
          attributeFilter: ["aria-hidden", "style"],
        });
        window.addEventListener("resize", sendBounds);
        this._sendBounds = sendBounds;
        queueMicrotask(() => {
          this.dispatchEvent(new Event("did-attach"));
          this.dispatchEvent(new Event("dom-ready"));
          sendBounds();
        });
      }
      disconnectedCallback() {
        if (this._ro) {
          this._ro.disconnect();
          this._ro = null;
        }
        this._observer?.disconnect();
        if (this._sendBounds) {
          window.removeEventListener("resize", this._sendBounds);
          this._sendBounds();
        }
        previewByWebContentsId.delete(this._id);
      }
      set src(value) {
        this._src = value || "about:blank";
        if (this._registration)
          void this._registration
            .then(() =>
              invoke("preview_navigate_by_webcontents", {
                webContentsId: this._id,
                url: this._src,
              }),
            )
            .catch(() => {});
      }
      get src() {
        return this._src;
      }
      set partition(_value) {}
      get partition() {
        return "persist:preview-default";
      }
      set preload(_value) {}
      set webpreferences(_value) {}
      getWebContentsId() {
        return this._id;
      }
      executeJavaScript() {
        return Promise.resolve(null);
      }
      reload() {
        void invoke("preview_reload_by_webcontents", { webContentsId: this._id });
      }
      goBack() {
        void invoke("preview_go_back_by_webcontents", { webContentsId: this._id });
      }
      goForward() {
        void invoke("preview_go_forward_by_webcontents", { webContentsId: this._id });
      }
      stop() {}
    }
    customElements.define("t3-preview-webview", T3PreviewWebview);
  }

  const invoke = (cmd, args, options) => {
    if (!I || typeof I.invoke !== "function") {
      return Promise.reject(new Error(`Tauri bridge unavailable: ${cmd}`));
    }
    return I.invoke(cmd, args ?? {}, options);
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
    baseName: "Appz Studio",
    stageLabel: "Dev",
    displayName: "Appz Studio (Dev)",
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
    setForwardedShortcuts: (shortcuts) => invoke("preview_set_forwarded_shortcuts", { shortcuts }),
    createTab: (tabId, defaults) => invoke("preview_create_tab", { tabId, defaults }),
    closeTab: (tabId) => invoke("preview_close_tab", { tabId }),
    registerWebview: (tabId, webContentsId) => {
      const element = previewByWebContentsId.get(webContentsId);
      const register = () => invoke("preview_register_webview", { tabId, webContentsId });
      if (!element) return register();
      element._registration ??= register()
        .then(async () => {
          if (!element.isConnected) return;
          element._sendBounds();
          if (element.src !== "about:blank") {
            await invoke("preview_navigate_by_webcontents", { webContentsId, url: element.src });
          }
        })
        .catch((error) => {
          element._registration = null;
          throw error;
        });
      return element._registration;
    },
    navigate: (tabId, url) => invoke("preview_navigate", { tabId, url }),
    goBack: (tabId) => invoke("preview_go_back", { tabId }),
    goForward: (tabId) => invoke("preview_go_forward", { tabId }),
    refresh: (tabId) => invoke("preview_refresh", { tabId }),
    stopLoading: (tabId) => invoke("preview_stop_loading", { tabId }),
    zoomIn: (tabId) => invoke("preview_zoom_in", { tabId }),
    zoomOut: (tabId) => invoke("preview_zoom_out", { tabId }),
    resetZoom: (tabId) => invoke("preview_reset_zoom", { tabId }),
    setZoomFactor: (tabId, zoomFactor) => invoke("preview_set_zoom_factor", { tabId, zoomFactor }),
    hardReload: (tabId) => invoke("preview_hard_reload", { tabId }),
    setColorScheme: (tabId, colorScheme) =>
      invoke("preview_set_color_scheme", { tabId, colorScheme }),
    setAudioMuted: (tabId, audioMuted) => invoke("preview_set_audio_muted", { tabId, audioMuted }),
    findInPage: (tabId, text, options) => invoke("preview_find_in_page", { tabId, text, options }),
    stopFindInPage: (tabId) => invoke("preview_stop_find_in_page", { tabId }),
    setShown: (tabId, shown) => invoke("preview_set_shown", { tabId, shown }),
    setCaptureDrawn: (tabId, drawn) => invoke("preview_set_capture_drawn", { tabId, drawn }),
    openDevTools: (tabId) => invoke("preview_open_devtools", { tabId }),
    clearCookies: (environmentId, profileId) =>
      invoke("preview_clear_cookies", { environmentId, profileId }),
    clearCache: (environmentId, profileId) =>
      invoke("preview_clear_cache", { environmentId, profileId }),
    getPreviewConfig: (environmentId, profileId, tunnelLoopback) =>
      invoke("preview_get_config", { environmentId, profileId, tunnelLoopback }),
    onTunnelAccessRequest: (listener) =>
      listen("desktop://preview-tunnel-access-request", (e) => listener((e && e.payload) || e)),
    resolveTunnelAccess: (requestId, url) =>
      invoke("preview_resolve_tunnel_access", { requestId, url }),
    onMouseEvent: noop,
    onPointerEvent: (listener) =>
      listen("desktop://preview-pointer-event", (e) => listener((e && e.payload) || e)),
    onScrollEvent: noop,
    onFindResult: (listener) =>
      listen("desktop://preview-find-result", (e) => listener((e && e.payload) || e)),
    onOpenLink: (listener) =>
      listen("desktop://preview-open-link", (e) => listener((e && e.payload) || e)),
    onRecordingInput: (listener) =>
      listen("desktop://preview-recording-input", (e) => listener((e && e.payload) || e)),
    onTabState: (listener) =>
      listen("desktop://preview-tab-state", (e) => {
        const p = (e && e.payload) || e || {};
        listener(p.tabId, p.state);
      }),
    setAnnotationTheme: (theme) => invoke("preview_set_annotation_theme", { theme }),
    setAnnotationSendEnabled: (tabId, enabled) =>
      invoke("preview_set_annotation_send_enabled", { tabId, enabled }),
    pickElement: (tabId, voice) => invoke("preview_pick_element", { tabId, voice }),
    cancelPickElement: (tabId) => invoke("preview_cancel_pick_element", { tabId }),
    captureScreenshot: (tabId) => invoke("preview_capture_screenshot", { tabId }),
    revealArtifact: (path) => invoke("preview_reveal_artifact", { path }),
    copyArtifact: (path) => invoke("preview_copy_artifact", { path }),
    startDisplayMediaCapture: (tabId) => invoke("preview_start_display_media_capture", { tabId }),
    stopDisplayMediaCapture: (tabId) => invoke("preview_stop_display_media_capture", { tabId }),
    onAnnotationVoiceEvent: (listener) =>
      listen("desktop://preview-annotation-voice-event", (e) => {
        const p = (e && e.payload) || e || {};
        listener(p.tabId, p.value);
      }),
    startAnnotationVoice: (tabId) => invoke("preview_start_annotation_voice", { tabId }),
    stopAnnotationVoice: (tabId) => invoke("preview_stop_annotation_voice", { tabId }),
    forwardPort: (environmentId, remotePort) =>
      invoke("preview_forward_port", { environmentId, remotePort }),
    stopPortForward: (environmentId, remotePort) =>
      invoke("preview_stop_port_forward", { environmentId, remotePort }),
    listPortForwards: () => invoke("preview_list_port_forwards"),
    sharesLoopback: (environmentId) => invoke("preview_shares_loopback", { environmentId }),
    onPortForwards: (listener) =>
      listen("desktop://preview-port-forwards", (e) => listener((e && e.payload) || e)),
    listBrowserImportSources: () => invoke("preview_list_browser_import_sources"),
    importBrowserCookies: (input) => invoke("preview_import_browser_cookies", { input }),
    pictureInPicture: {
      open: (tabId) => invoke("preview_picture_in_picture_open", { tabId }),
      close: (tabId) => invoke("preview_picture_in_picture_close", { tabId }),
    },
    recording: {
      onInput: (listener) =>
        listen("desktop://preview-recording-input", (e) => listener((e && e.payload) || e)),
      captureFrame: (tabId) => invoke("preview_recording_start", { tabId }),
      startScreencast: async () => {},
      stopScreencast: (tabId) => invoke("preview_recording_stop", { tabId }),
      save: (tabId, mimeType, data) =>
        invoke("preview_recording_save", data, {
          headers: { "x-t3-preview-tab-id": tabId, "x-t3-preview-mime-type": mimeType },
        }),
    },
    onStateChange: (listener) =>
      listen("desktop://preview-tab-state", (e) => {
        const p = (e && e.payload) || e || {};
        listener(p.tabId, p.state);
      }),
    readArtifact: async (artifactId, maxBytes) =>
      new Uint8Array(await invoke("preview_read_artifact", { artifactId, maxBytes })),
    copyArtifactToClipboard: (path) => invoke("preview_copy_artifact", { path }),
    annotationVoice: {
      onEvent: (listener) =>
        listen("desktop://preview-annotation-voice-event", (e) => {
          const p = (e && e.payload) || e || {};
          listener(p.tabId, p.value);
        }),
      update: (state) => invoke("preview_annotation_voice_update", { state }),
    },
    appleSpeech: {
      supportedLocales: () => Promise.resolve([]),
      prepare: () => Promise.reject(new Error("speech is not ported yet")),
      transcribe: () => Promise.reject(new Error("speech is not ported yet")),
    },
  };
  let cachedBearerToken = null;
  let pendingBearerToken = null;
  function getLocalBearerToken() {
    if (typeof cachedBearerToken === "string" && cachedBearerToken.length > 0) {
      return Promise.resolve(cachedBearerToken);
    }
    if (!pendingBearerToken) {
      pendingBearerToken = invoke("get_local_environment_bearer_token")
        .then((token) => {
          if (typeof token === "string" && token.length > 0) {
            cachedBearerToken = token;
          }
          return token;
        })
        .finally(() => {
          pendingBearerToken = null;
        });
    }
    return pendingBearerToken;
  }

  async function getDeliveredFiles(origin, threadId) {
    const local = window.__T3_NATIVE_SERVER__;
    if (!local || new URL(local).origin !== origin)
      throw new Error("Select a thread in the local environment.");
    const url = new URL("/api/delivered-files", local);
    url.searchParams.set("threadId", threadId);
    const bearer = await getLocalBearerToken();
    const response = await fetch(url, {
      headers: { Authorization: `Bearer ${bearer}` },
      redirect: "error",
    });
    if (!response.ok) throw new Error("Could not load delivered files.");
    return response.json();
  }

  async function saveDeliveredFile(file) {
    const bearer = await getLocalBearerToken();
    const response = await fetch(file.downloadUrl, {
      headers: { Authorization: `Bearer ${bearer}` },
      redirect: "error",
    });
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
    getLocalEnvironmentBearerToken: () => getLocalBearerToken(),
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
    setTailscaleServeEnabled: (input) => invoke("set_tailscale_serve_enabled", { input }),
    getAdvertisedEndpoints: () => invoke("get_advertised_endpoints"),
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
    document.addEventListener(
      "DOMContentLoaded",
      () => {
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = "Delivered files";
        button.hidden = true;
        button.style.cssText =
          "position:fixed;right:16px;bottom:16px;z-index:40;padding:6px 12px;border:1px solid var(--border);border-radius:8px;background:var(--background);color:var(--foreground)";
        const dialog = document.createElement("dialog");
        dialog.setAttribute("aria-label", "Delivered files");
        dialog.style.cssText =
          "position:fixed;inset:0;margin:auto;width:min(480px,90vw);max-height:75vh;padding:20px;border:1px solid var(--border);border-radius:12px;background:var(--background);color:var(--foreground)";
        const header = document.createElement("div");
        header.style.cssText =
          "display:flex;justify-content:space-between;align-items:center;margin-bottom:12px";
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
          const route =
            /^\/threads\/([^/]+)\/([^/]+)\/?$/.exec(window.location.pathname) ??
            /^#\/(?:threads\/)?([^/]+)\/([^/]+)\/?$/.exec(window.location.hash);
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
          .then((response) => (response.ok ? response.json() : null))
          .then((descriptor) => {
            environmentId = descriptor?.environmentId;
            sync();
          })
          .catch(() => {});
        button.onclick = async () => {
          const route = selected();
          if (!route) return;
          const path = window.location.href;
          body.textContent = "Loading…";
          dialog.showModal();
          try {
            const { files } = await getDeliveredFiles(
              window.location.origin,
              decodeURIComponent(route[2]),
            );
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
                  void saveDeliveredFile(file).catch((error) => {
                    row.textContent = error.message;
                  });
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
      },
      { once: true },
    );
  }
})();
