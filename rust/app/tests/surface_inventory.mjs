import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import { anonymousHttpCases } from "./http_surface_cases.mjs";

const root = new URL("../../../", import.meta.url);
const read = (path) => NodeFS.readFileSync(new URL(path, root), "utf8");
const sorted = (values) => [...new Set(values)].sort();

function files(dir, suffix) {
  return NodeFS.readdirSync(new URL(dir, root), { withFileTypes: true })
    .flatMap((entry) => {
      const path = NodePath.posix.join(dir, entry.name);
      if (entry.isDirectory()) return files(path + "/", suffix);
      return entry.name.endsWith(suffix) && !entry.name.endsWith(".test.ts") ? [path] : [];
    })
    .sort();
}

function collect(paths, patterns) {
  return paths.flatMap((file) => {
    const source = read(file);
    return patterns.flatMap((pattern) =>
      [...source.matchAll(pattern)].map((match) => ({
        value: match[1],
        file,
        line: source.slice(0, match.index).split("\n").length,
      })),
    );
  });
}

function nodeCommands(paths) {
  const declarations = paths.flatMap((file) => {
    const source = read(file);
    const makes = [
      ...source.matchAll(/(?:(\w+)\s*=\s*(?:\([^\n]*\)\s*=>\s*)?)?Command\.make\(\s*"([^"]+)"/g),
    ];
    return makes.flatMap((make, index) => {
      if (!make[1]) return [];
      const isRoot = make[1] === "makeCli";
      const next = makes[index + 1]?.index ?? source.length;
      const where = source.indexOf("Command.withSubcommands([", make.index);
      const children =
        where >= 0 && where < next
          ? source.slice(
              where,
              isRoot ? source.indexOf("\n    ]),", where) : source.indexOf("])", where),
            )
          : "";
      return [{ symbol: make[1], name: make[2], children, file }];
    });
  });
  const commands = [];
  function visit({ name, children, file }, parent = "") {
    const path = name === "t3" ? "" : [parent, name].filter(Boolean).join(" ");
    commands.push(path);
    for (const child of declarations) {
      if (
        (file === paths[0] || child.file === file) &&
        new RegExp("\\b" + child.symbol + "\\b").test(children)
      )
        visit(child, path);
    }
    for (const [, inline] of children.matchAll(/Command\.make\("([^"]+)"/g)) {
      commands.push([path, inline].filter(Boolean).join(" "));
    }
  }
  visit(declarations.find(({ symbol }) => symbol === "makeCli"));
  // up.ts mounts the cloud-only connect group from connect.ts as a separate
  // subcommand array. The public-config-disabled entry is still in binCli.ts.
  const connect = paths.find((file) => file.endsWith("/connect.ts"));
  const cloud = /const connectSubcommands = \[([^\]]+)\]/.exec(read(connect))[1];
  for (const child of declarations) {
    if (child.file === connect && new RegExp("\\b" + child.symbol + "\\b").test(cloud)) {
      visit(child, "connect");
    }
  }
  return sorted(commands);
}

function rpcMethods() {
  const rpc = read("packages/contracts/src/rpc.ts");
  const orchestration = read("packages/contracts/src/orchestrationV2.ts");
  const table = (source, name) =>
    new Map(
      [
        ...source
          .split("const " + name + " = {")[1]
          .split("\n}")[0]
          .matchAll(/(\w+):\s*"([^"]+)"/g),
      ].map(([, key, value]) => [key, value]),
    );
  const names = {
    WS_METHODS: table(rpc, "WS_METHODS"),
    ORCHESTRATION_V2_WS_METHODS: table(orchestration, "ORCHESTRATION_V2_WS_METHODS"),
  };
  return new Map(
    [...rpc.matchAll(/Rpc\.make\(\s*(WS_METHODS|ORCHESTRATION_V2_WS_METHODS)\.(\w+)/g)].map(
      ([, group, key]) => {
        if (!names[group].has(key)) throw new Error("Unresolved RPC method " + group + "." + key);
        return [names[group].get(key), group + "." + key];
      },
    ),
  );
}

function recordedCommands(commands) {
  const evidence = {};
  const longestFirst = [...commands].sort((a, b) => b.length - a.length);
  for (const dir of ["rust/app-cases", "rust/project-cli-parity/rust/app-cases"]) {
    const { recorded } = JSON.parse(read(dir + "/rust-anything.json"));
    const caseFiles = NodeFS.readdirSync(new URL(dir + "/", root)).filter((name) =>
      name.endsWith(".toml"),
    );
    for (const filename of caseFiles) {
      const name = filename.slice(0, -".toml".length);
      const argv = JSON.parse(/^args = (\[.*\])$/m.exec(read(dir + "/" + filename))[1]);
      const command = longestFirst.find(
        (path) => path === "" || path.split(" ").every((word, i) => word === argv[i]),
      );
      (evidence[command] ??= []).push({ name, argv, listedInManifest: recorded.includes(name) });
    }
  }
  return evidence;
}

// This inventory indexes declaration sites and dispatch candidates. Dynamic
// registration, feature gates, schemas, policy and runtime behavior need live checks.
export function inventory() {
  const bin = "apps/server/src/binCli.ts";
  const cli = [bin, ...files("apps/server/src/cli/", ".ts")];
  const nodeSource = files("apps/server/src/", ".ts");
  const rustSource = files("rust/app/src/", ".rs");
  const help = JSON.parse(read("rust/app/data/help.json"));
  const nodeMcp = collect(
    nodeSource.filter((p) => p.includes("/mcp/")),
    [/Tool\.make\(\s*("([^"]+)"|[\w.]+)\s*,/g],
  ).map((entry) => ({ ...entry, value: entry.value.replace(/^"|"$/g, "") }));
  const toolNames = collect(
    [...nodeSource, ...files("packages/shared/src/", ".ts")],
    [/(?:const|let)\s+(\w+)\s*(?::[^=\n]+)?=\s*"[a-z][a-z0-9_]*"/g],
  );
  for (const tool of nodeMcp) {
    if (/^[A-Z_]+$/.test(tool.value.split(".").at(-1))) {
      const name = tool.value.split(".").at(-1);
      const definition = toolNames.find((entry) => entry.value === name);
      if (definition)
        tool.value = /"([^"]+)"/.exec(read(definition.file).split("\n")[definition.line - 1])[1];
    }
  }

  const nodeHttp = ["packages/contracts/src/environmentHttp.ts", ...nodeSource];
  const http = [];
  for (const file of nodeHttp) {
    const source = read(file);
    const routes = [
      ...source.matchAll(
        /HttpApiEndpoint\.(get|post|put|patch|del|delete|head|options)\(\s*"[^"]+",\s*("[^"]+"|[\w.]+)/g,
      ),
      ...source.matchAll(/HttpRouter\.add\(\s*"([A-Z*]+)",\s*("[^"]+"|[\w.]+|`[^`]+`)/g),
    ];
    for (const match of routes) {
      const [, method, selector] = match;
      const constant = new RegExp(
        "\\bconst\\s+" + selector.replaceAll(".", "\\.") + '\\s*=\\s*"([^"]+)"',
      );
      const path = /^"/.test(selector)
        ? JSON.parse(selector)
        : (constant.exec(source)?.[1] ?? selector);
      http.push({
        value: (method === "del" ? "DELETE" : method.toUpperCase()) + " " + path,
        file,
        line: source.slice(0, match.index).split("\n").length,
      });
    }
  }

  const mcpTransport = "apps/server/src/mcp/McpHttpServer.ts";
  const mcpPath = "apps/server/src/httpCors.ts";
  const transport = /McpServer\.layerHttp\(\{[^}]*\bpath:\s*MCP_HTTP_PATH\b/.exec(
    read(mcpTransport),
  );
  if (transport) {
    http.push(
      ...collect([mcpPath], [/const MCP_HTTP_PATH = "([^"]+)"/g]).map((entry) => ({
        ...entry,
        value: "MCP " + entry.value,
      })),
    );
  }

  const rpcKeys = rpcMethods();
  const rpc = sorted(rpcKeys.keys());
  const rustRpcFiles = rustSource.filter((file) => file.includes("/serve/"));
  const rustRpcSource = rustRpcFiles.map((file) => read(file).split("#[cfg(test)]")[0]).join("\n");
  const node = {
    commands: nodeCommands(cli),
    flags: collect(cli, [/Flag\.(?:[A-Z]\w*|withAlias)\(\s*"([^"]+)"/g]),
    mcp: nodeMcp,
    rpc,
    http,
  };
  const rust = {
    commands: Object.keys(help).sort(),
    directDispatchCommands: collect(
      ["rust/app/src/main.rs"],
      [/\bcommand == "([a-z_][a-z0-9_-]+)"/g],
    ),
    flags: collect(
      rustSource.filter((file) =>
        /\/(?:main|\w*cli|serve|serve_port|ssh_port)\.rs$|\/\w+_cli\//.test(file),
      ),
      [/"(--?[a-z][a-z0-9-]*)"/g, /\.long\(\s*"([a-z][a-z0-9-]*)"/g],
    ),
    mcp: collect(
      [
        "rust/app/src/mcp_server.rs",
        "rust/app/src/mcp_server/preview_tabs.rs",
        "rust/app/src/serve/preview.rs",
        "rust/app/src/serve/issues/mcp.rs",
        "rust/app/src/serve/attachments/delivery.rs",
      ],
      [/\(\s*"([a-z][a-z0-9_]+)",\s*"/g, /"name"\s*:\s*"([a-z][a-z0-9_]+)"/g],
    ).concat(collect(["rust/app/src/skills_mcp.rs"], [/const \w+: &str = "(t3_skill_[a-z_]+)";/g])),
    rpc: rpc.filter((method) => rustRpcSource.includes(JSON.stringify(method))),
    http: collect(
      rustSource.filter((file) =>
        /\/serve(?:\/|\.rs$)|\/(?:mcp_server|design|project_coordination)(?:\/|\.rs$)/.test(file),
      ),
      [/"(\/(?:api|ws|oauth|mcp|\.well-known)(?:\/[^"\\\s]*)?)"/g],
    ),
  };
  const recordedCli = recordedCommands(sorted([...node.commands, ...rust.commands]));
  const withoutCliFixture = node.commands.filter((path) => !Object.hasOwn(recordedCli, path));
  const withoutCliRecording = node.commands.filter(
    (path) => !recordedCli[path]?.some(({ listedInManifest }) => listedInManifest),
  );
  const recordedCliFlags = sorted(
    Object.values(recordedCli)
      .flat()
      .flatMap(({ argv }) =>
        argv.filter((arg) => /^--?[a-z]/.test(arg)).map((arg) => arg.split("=")[0]),
      ),
  );
  const anonymousHttpComparisons = {};
  for (const { method, path, declaration = `${method} ${path}`, name } of anonymousHttpCases) {
    (anonymousHttpComparisons[declaration] ??= []).push(name);
  }
  const authenticatedComparisons = {
    http: Object.fromEntries(
      [
        "POST /oauth/mcp/register",
        "GET /oauth/mcp/authorize",
        "POST /oauth/mcp/approval",
        "POST /oauth/mcp/decision",
        "POST /oauth/mcp/token",
        "POST /oauth/mcp/revoke",
      ].map((route) => [route, ["local browser PKCE"]]),
    ),
    rpc: {
      "preview.open": ["preview tab sessions and events"],
      "preview.resize": ["preview tab sessions and events"],
      "preview.adjust": ["preview tab sessions and events"],
      "preview.close": ["preview tab sessions and events"],
      "preview.list": ["preview tab sessions and events"],
      "preview.reportStatus": ["preview tab sessions and events"],
      subscribePreviewEvents: ["preview tab sessions and events"],
      "orchestration.getThreadFamily": [
        "family from a deleted member",
        "unknown family",
        "family active provider work",
        "family inherited history stops at the forked run",
      ],
      "server.upsertKeybinding": ["keybindings"],
      "server.removeKeybinding": ["keybindings"],
      "orchestration.forceStopThread": [
        "force-stop rejects a superseded run",
        "force-stop settles background work after a completed run",
        "Codex force-stop preserves the sibling and queued follow-up",
      ],
      // scheduled_tasks_parity.mjs --peer-links (peer_link_rpc_cases.mjs)
      "peerLinks.list": ["empty list", "listed", "empty again"],
      "peerLinks.link": [
        "not http",
        "plain http elsewhere",
        "not T3 Code",
        "nothing listening",
        "expected environment on loopback",
        "self",
        "unknown pairing code",
        "link",
      ],
      "peerLinks.unlink": ["unlink", "unlink again"],
      "server.getNpmRelease": ["server-checks"],
      "server.checkOtlpEndpoint": ["server-checks"],
    },
    mcp: {
      // review_guide_parity.mjs
      write_pull_request_guides: ["write while guides are off", "write nothing", "read only write"],
      read_pull_request_guide: ["read a repository with no project"],
      t3_thread_search: [
        "thread title search",
        "thread message search",
        "exact Unicode title search",
        "single-word typo title search",
        "multiword typo title search",
        "cross-field title search",
        "filler word title search",
        "long Unicode message snippet",
        "link text message snippet",
        "stroke letter the message index keeps",
        "exact phrase message search",
        "two-character CJK message search",
        "short word narrows message search",
      ],
      t3_queue: ["queue list", "queue read", "read-only queue write"],
      t3_thread_organize: ["thread organize"],
      t3_thread_configure: ["thread configure"],
      t3_thread_update: ["thread rename"],
      send_to_user: ["thread configure"],
      t3_attachment_prepare_upload: ["MCP attachment preparation and scoped discard"],
      t3_attachment_discard: ["MCP attachment preparation and scoped discard"],
      t3_thread_send_attachments: ["MCP attachment send, upload errors and restart"],
    },
  };

  const helpMissingInRust = node.commands.filter((path) => !rust.commands.includes(path));
  const withoutRustMcpDeclaration = sorted(node.mcp.map(({ value }) => value)).filter(
    (name) => !rust.mcp.some(({ value }) => value === name),
  );
  const withoutRustRpcLiteral = rpc.filter((method) => !rust.rpc.includes(method));
  const reviewedGaps = JSON.parse(read("rust/app/tests/surface_gaps.json"));
  const reviewByName = new Map(
    reviewedGaps.flatMap((review) =>
      [review.name, ...(review.relatedNames ?? [])].map((name) => [
        review.surface + ":" + name,
        review,
      ]),
    ),
  );
  const ws = "apps/server/src/ws.ts";
  const wsSource = read(ws);
  const candidateTriage = [
    ...helpMissingInRust.map((name) => ({ surface: "cli", name })),
    ...withoutRustMcpDeclaration.map((name) => ({
      surface: "mcp",
      name,
      nodeDeclaration: node.mcp.find(({ value }) => value === name),
    })),
    ...withoutRustRpcLiteral.map((name) => ({
      surface: "rpc",
      name,
      nodeDispatchSite: wsSource.includes("[" + rpcKeys.get(name) + "]")
        ? { file: ws, key: rpcKeys.get(name) }
        : null,
    })),
  ].map((candidate) => {
    const { surface, name } = candidate;
    const review = reviewByName.get(surface + ":" + name);
    return {
      ...candidate,
      status: review?.status ?? "unverified",
      ...(review ? { review: review.name } : {}),
    };
  });
  return {
    node,
    rust,
    recordedCli,
    helpMissingInRust,
    withoutCliFixture,
    withoutCliRecording,
    reviewedGaps,
    candidateTriage,
    recordedCliFlags,
    anonymousHttpComparisons,
    authenticatedComparisons,
    // Flag spellings alone do not identify a declaration. HTTP rejection
    // cases do not exercise individual MCP tools or RPC methods.
    withoutMappedCases: {
      commands: withoutCliRecording,
      flags: node.flags,
      mcp: node.mcp.filter(({ value }) => !Object.hasOwn(authenticatedComparisons.mcp, value)),
      rpc: node.rpc.filter((name) => !Object.hasOwn(authenticatedComparisons.rpc, name)),
      http: node.http.filter(
        ({ value }) =>
          !Object.hasOwn(anonymousHttpComparisons, value) &&
          !Object.hasOwn(authenticatedComparisons.http, value),
      ),
    },
    withoutRustMcpDeclaration,
    withoutRustRpcLiteral,
  };
}

if (process.argv[1] && import.meta.url === NodeURL.pathToFileURL(process.argv[1]).href) {
  console.log(JSON.stringify(inventory(), null, 2));
}
