import { spawn } from "node:child_process";
import path from "node:path";

const DEBOUNCE_MS = 400;
const MAX_COALESCE_MS = 2_000;
const IDLE_MS = 60_000;
const HELPER_MS = 25_000;
const PREPARE_MS = 1_500;
const MUTATIONS = new Set(["write", "edit", "fs_write", "fs_edit"]);
const WARN = new Set([
  "baseline-changed", "conflict", "invalid-credential", "invalid-registry-receipt",
  "invalid-registry-request", "invalid-skill", "local-check-failed", "permission-denied",
  "registry-unavailable", "remote-drift", "revision-limit", "save-candidates-limit", "state-limit", "unsafe-file",
  "unstable-file", "validation-rejected", "review-candidates-limit", "review-version-conflict",
  "review-guard-unsupported",
  "discovery-directory-changed", "discovery-directory-unavailable", "discovery-directory-limit",
  "discovery-skill-limit", "discovery-path-mismatch",
]);

function options(api) {
  const config = api.pluginConfig;
  if (!path.isAbsolute(config.reconcile_command[0])) {
    throw new Error("Skillstore sync requires an absolute helper executable.");
  }
  const agents = api.config.agents;
  const listed = agents?.list?.find((entry) => entry.id === config.agent);
  if (!listed && (config.agent !== "main" || (agents?.list?.length ?? 0) > 0)) {
    throw new Error("Skillstore sync requires a configured OpenClaw agent.");
  }
  const profile = api.runtime.state.resolveStateDir();
  const workspace = listed?.workspace ?? agents?.defaults?.workspace;
  const root = config.scope === "workspace" ? workspace : profile;
  if (typeof root !== "string" || !path.isAbsolute(root) || !path.isAbsolute(profile)) {
    throw new Error("Skillstore sync requires an explicitly rooted profile or workspace.");
  }
  const { registry, owner, token_file, executable, skills = {}, discovery } = config;
  return {
    agent: config.agent,
    workspace,
    command: config.reconcile_command,
    request: {
      schema: 1, profile, root, scope: `openclaw-${config.scope}`,
      state_dir: path.join(profile, "skillstore-sync"), registry, owner, token_file, executable, skills, discovery,
    },
  };
}

function relevantMutation(event, context, settings, prepare = false) {
  if (context.agentId !== settings.agent || (!prepare &&
      (event.error || !event.result || event.result.isError === true || event.result.details?.error))) {
    return false;
  }
  const details = event.result?.details;
  let written;
  if (MUTATIONS.has(event.toolName)) {
    written = event.params?.path ?? event.params?.file_path;
  } else if (event.toolName === "skill_workshop" && settings.request.scope === "openclaw-workspace") {
    if (prepare) {
      return true;
    }
    if (details?.status === "applied" || details?.status === "written") {
      written = details.skillPath ?? details.filePath;
    }
  } else if (event.toolName === "apply_patch") {
    // Tool completion confirms the patch result. The helper independently scopes the tree.
    return true;
  }
  if (typeof written !== "string" || (!path.isAbsolute(written) && !settings.workspace)) {
    return false;
  }
  const target = path.resolve(settings.workspace ?? settings.request.root, written);
  const skillsRoot = path.join(settings.request.root, "skills");
  function beneath(directory, depth) {
    const relative = path.relative(directory, target);
    return relative !== "" && relative !== ".." && !relative.startsWith(`..${path.sep}`) &&
      !path.isAbsolute(relative) && relative.split(path.sep).length >= depth;
  }
  return (settings.request.discovery && beneath(path.join(skillsRoot, settings.request.discovery.directory), 2)) ||
    Object.entries(settings.request.skills).some(([name, policy]) => beneath(path.join(skillsRoot, policy.path ?? name), 1));
}

function run(settings, logger, signal, prepare = false) {
  return new Promise((resolve) => {
    const [command, ...args] = settings.command;
    const env = {};
    for (const key of ["PATH", "HOME", "LANG", "LC_ALL", "SSL_CERT_FILE", "SSL_CERT_DIR"]) {
      if (process.env[key] !== undefined) {
        env[key] = process.env[key];
      }
    }
    const child = spawn(command, args, { env, signal, stdio: ["pipe", "pipe", "ignore"] });
    let response = "";
    const timeout = setTimeout(() => child.kill("SIGKILL"), prepare ? PREPARE_MS : HELPER_MS);
    child.stdin.on("error", () => {});
    child.stdout.setEncoding("utf8").on("data", (part) => {
      response += part;
      if (response.length > 64 * 1024) {
        child.kill("SIGKILL");
      }
    });
    child.on("error", () => {});
    child.on("close", (code) => {
      clearTimeout(timeout);
      let ready = false;
      try {
        if (code !== 0) {
          throw new Error("helper failed");
        }
        const receipt = JSON.parse(response);
        if (receipt.status !== "busy") {
          const discovery = receipt.discovery?.status;
          ready = discovery === "ready";
          if (WARN.has(discovery)) {
            logger.warn(`Skillstore discovery: ${discovery}.`);
          }
          for (const [name, outcome] of Object.entries(prepare ? {} : receipt.skills)) {
            if (/^[a-z0-9-]{1,64}$/.test(name) && WARN.has(outcome.status)) {
              if (outcome.status === "review-version-conflict") {
                logger.warn(`Skillstore sync for ${name}: this review version is already bound. Choose an unused version.`);
              } else if (outcome.status === "review-guard-unsupported") {
                logger.warn(`Skillstore sync for ${name}: upgrade the registry and sync helper to resume automatic review.`);
              } else {
                logger.warn(`Skillstore sync for ${name}: ${outcome.status}.`);
              }
            }
          }
        }
      } catch {
        if (!signal.aborted) {
          logger.warn("Skillstore sync could not finish. Check the profile configuration and registry.");
        }
      }
      resolve(ready);
    });
    child.stdin.end(JSON.stringify(prepare ? { ...settings.request, prepare: true } : settings.request));
  });
}

export default {
  id: "skillstore-sync",
  name: "Skillstore Sync",
  register(api) {
    if (api.registrationMode !== "full") {
      return;
    }
    let settings;
    try {
      settings = options(api);
    } catch {
      api.logger.warn("Skillstore sync requires a configured OpenClaw agent and an explicit scope.");
      return;
    }
    const controller = new AbortController();
    let timer;
    let idle;
    let active;
    let queued = false;
    let queuedAt;
    let gateway = false;
    let prepared = false;
    let preparation;

    async function reconcile() {
      if (controller.signal.aborted || active) {
        return;
      }
      queued = false;
      queuedAt = undefined;
      active = run(settings, api.logger, controller.signal);
      try {
        if (await active) {
          prepared = true;
        }
      } finally {
        active = undefined;
      }
      if (queued && !controller.signal.aborted) {
        if (gateway) {
          schedule();
        } else {
          await reconcile();
        }
      }
    }

    function schedule() {
      // Keep one bounded debounce timer and a single queued pass during in-flight work.
      queued = true;
      const now = Date.now();
      queuedAt ??= now;
      if (!active && !controller.signal.aborted) {
        clearTimeout(timer);
        const delay = Math.max(0, Math.min(DEBOUNCE_MS, MAX_COALESCE_MS - (now - queuedAt)));
        timer = setTimeout(() => {
          timer = undefined;
          void reconcile();
        }, delay);
      }
    }

    if (settings.request.discovery) {
      api.on("before_tool_call", async (event, context) => {
        if (prepared || !relevantMutation(event, context, settings, true)) {
          return;
        }
        preparation ??= run(settings, api.logger, controller.signal, true);
        try {
          prepared ||= await preparation;
        } finally {
          preparation = undefined;
        }
      }, { priority: -10, timeoutMs: PREPARE_MS + 250 });
    }
    api.on("after_tool_call", (event, context) => {
      if (relevantMutation(event, context, settings)) {
        if (gateway) {
          schedule();
        } else {
          // The one-shot CLI can exit as soon as the native tool loop ends.
          queued = true;
          return reconcile();
        }
      }
    });
    api.on("gateway_start", () => {
      gateway = true;
      schedule();
      idle = setInterval(schedule, IDLE_MS);
      idle.unref();
    });
    api.on("gateway_stop", () => {
      clearTimeout(timer);
      clearInterval(idle);
      controller.abort();
    });
  },
};
