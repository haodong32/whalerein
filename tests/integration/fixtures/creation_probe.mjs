// Prepare a real DSH workspace and observe native creation after placement.
import { appendFileSync, existsSync, readFileSync, realpathSync, unlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';

const installed = createRequire(realpathSync(process.argv[1]));
const { RemoteError } = await import(installed.resolve('@deepseek-ai/dsh-typert-protocol'));

export const name = 'whalerein-creation-probe';
export const inject = [
  'sessionController', 'workspaceController', 'workspaceRegistry', 'agentPresets',
  'sessions', 'sessionQuery',
];

export function apply(ctx) {
  const file = process.env.WHALEREIN_FIXTURE_CREATION_PROBE;
  if (!file) throw new Error('Creation probe path is required');
  const controller = ctx.sessionController;
  const originalList = controller.list;
  const originalCreate = controller.create;
  let ready;
  const prepare = () => ready ??= (async () => {
    const { workspace } = await ctx.workspaceController.create({ path: process.cwd() });
    const preset = await ctx.agentPresets.resolve();
    writeFileSync(file, JSON.stringify({ workspaceId: workspace.workspaceId, presetId: preset.id }), { mode: 0o600 });
    return workspace.workspaceId;
  })();

  async function observePersistence(sessionId) {
    let persisted = false;
    try {
      const observation = await ctx.sessionQuery.observeSession(sessionId);
      try {
        persisted = observation.header.id === sessionId;
      } finally {
        await observation[Symbol.asyncDispose]();
      }
    } catch {
      // No matching durable header was observed.
    }
    writeFileSync(file + '.fault-facts', JSON.stringify({ persisted }), { mode: 0o600 });
  }

  async function createWithFault(request, workspace, kind) {
    if (kind === 'attach' || kind === 'unproven-attach') {
      const attach = workspace.attachSession;
      workspace.attachSession = async () => {
        writeFileSync(file + '.fault-facts', JSON.stringify({ attachmentEntered: true }), { mode: 0o600 });
        throw new Error('Fixture workspace attachment failed');
      };
      try {
        return await originalCreate.call(this, request);
      } catch (error) {
        if (kind === 'unproven-attach' && error?.code === 'session/workspace-attach-failed') {
          // A real write took place, but the receipt names another Session.
          // The Host must keep this result ambiguous across replay.
          throw new RemoteError(error.code, 'Fixture attachment identity mismatch', {
            ...error.details, sessionId: 'fixture-other-session',
          });
        }
        throw error;
      } finally {
        workspace.attachSession = attach;
      }
    }

    const presets = ctx.agentPresets;
    const originalMount = presets.mount;
    const code = {
      'nested-workspace': 'workspace/not-found',
      'nested-attachment': 'session/workspace-attach-failed',
    }[kind];
    if (!code || !request.sessionId) throw new Error('Fixture requires a nested fault and preferred session');
    presets.mount = async () => {
      // Mount runs after the native Session header is written. A nested
      // error can report an unrelated identity without proving the outcome.
      throw new RemoteError(code, 'Fixture nested workspace failure', { sessionId: 'fixture-other-session' });
    };
    try {
      return await originalCreate.call(this, request);
    } catch (error) {
      await observePersistence(request.sessionId);
      throw error;
    } finally {
      presets.mount = originalMount;
    }
  }

  const observedList = async function (...args) {
    await prepare();
    const archive = file + '.archive';
    if (existsSync(archive)) {
      const sessionId = readFileSync(archive, 'utf8');
      unlinkSync(archive);
      const result = await ctx.workspaceController.archiveSession({ sessionId });
      writeFileSync(file + '.archive-facts', JSON.stringify({
        archived: result.archivedSessionIds.includes(sessionId),
      }), { mode: 0o600 });
    }
    return originalList.apply(this, args);
  };
  const observedCreate = async function (request, ...args) {
    const workspaceId = await prepare();
    const workspace = ctx.workspaceRegistry.get(workspaceId);
    const fault = file + '.fault';
    if (existsSync(fault)) {
      const kind = readFileSync(fault, 'utf8');
      unlinkSync(fault);
      return createWithFault.call(this, request, workspace, kind);
    }
    const result = await originalCreate.call(this, request, ...args);
    const native = ctx.sessions.get(result.sessionId);
    appendFileSync(file + '.facts', JSON.stringify({
      sessionId: result.sessionId,
      attached: workspace.sessionIds.includes(result.sessionId),
      presetId: ctx.agentPresets.presetForSession(native),
    }) + '\n', { mode: 0o600 });
    return result;
  };
  controller.list = observedList;
  controller.create = observedCreate;
  return () => {
    if (controller.list === observedList) controller.list = originalList;
    if (controller.create === observedCreate) controller.create = originalCreate;
  };
}
