// Test-only decoration of the native controller used by the App Server.
import { existsSync, readFileSync, unlinkSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-fork-probe';
export const inject = ['sessionController', 'workspaceController', 'workspaceRegistry', 'agentPresets'];

export function apply(ctx) {
  const path = process.env.WHALEREIN_FIXTURE_FORK_PROBE;
  if (!path) throw new Error('Fork probe path is required');
  const controller = ctx.sessionController;
  const fork = controller.fork;
  const observe = facts => writeFileSync(path + '.facts', JSON.stringify(facts), { mode: 0o600 });

  async function probedFork(request) {
    if (!existsSync(path)) return fork.call(this, request);
    const { mode, victim } = JSON.parse(readFileSync(path, 'utf8'));
    unlinkSync(path);
    if (mode === 'postchange') {
      await fork.call(this, request);
      observe({ entered: true, created: true });
      throw new Error('Fixture fault after native fork');
    }
    if (mode === 'workspace') {
      const result = await ctx.workspaceController.create({ path: process.cwd() });
      const workspace = ctx.workspaceRegistry.get(result.workspace.workspaceId);
      await workspace.attachSession(request.sessionId);
      const attach = workspace.attachSession;
      workspace.attachSession = async () => {
        observe({ entered: true, attachFailed: true });
        throw new Error('Fixture workspace attach fault');
      };
      try {
        return await fork.call(this, request);
      } finally {
        workspace.attachSession = attach;
      }
    }
    if (mode === 'preset-spoof') {
      const presets = ctx.agentPresets;
      const resolve = presets.resolve;
      presets.resolve = async () => {
        observe({ entered: true, presetFailed: true });
        throw Object.assign(new Error('Fixture nested preset fault'), {
          code: 'session/workspace-attach-failed',
          data: { sessionId: victim },
        });
      };
      try {
        return await fork.call(this, request);
      } finally {
        presets.resolve = resolve;
      }
    }
    throw new Error('Unsupported fork probe');
  }

  controller.fork = probedFork;
  writeFileSync(path + '.ready', '', { mode: 0o600 });
  return () => {
    if (controller.fork === probedFork) controller.fork = fork;
    unlinkSync(path + '.ready');
  };
}
