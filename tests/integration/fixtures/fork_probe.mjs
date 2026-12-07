// Test-only decoration of the native controller used by the App Server.
import { existsSync, readFileSync, unlinkSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-fork-probe';
export const inject = [
  'sessionController', 'workspaceController', 'workspaceRegistry',
  'agentPresets', 'agents', 'agentDefaultModel',
];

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
    if (mode === 'privacy-observe') {
      const result = await fork.call(this, request);
      process.stderr.write('Fixture native fork completed\n');
      return result;
    }
    if (mode === 'workspace' || mode === 'attached-workspace') {
      let workspace;
      if (mode === 'workspace') {
        const result = await ctx.workspaceController.create({ path: process.cwd() });
        workspace = ctx.workspaceRegistry.get(result.workspace.workspaceId);
        await workspace.attachSession(request.sessionId);
      } else {
        workspace = ctx.workspaceRegistry.list().find(row => row.sessionIds.includes(request.sessionId));
        if (!workspace) throw new Error('Fixture parent has no workspace');
      }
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
    if (mode === 'inheritance') {
      const parent = ctx.agents.get(request.sessionId);
      const presets = ctx.agentPresets;
      const defaults = ctx.agentDefaultModel;
      const preset = presets.presetForSession(parent.session);
      const selection = parent.model.current();
      const original = defaults.currentSelection;
      // Change the source-wide default during fork to distinguish a fallback
      // from the selection and preset inherited from the completed parent.
      const fallback = { provider: 'fixture-default-provider', model: 'fixture-default-model' };
      defaults.currentSelection = () => fallback;
      try {
        const result = await fork.call(this, request);
        const child = ctx.agents.get(result.sessionId);
        observe({
          defaultFallback: child?.model?.options?.provider === fallback.provider &&
            child?.model?.options?.model === fallback.model,
          currentInherited: Boolean(selection) &&
            JSON.stringify(child?.model?.current()) === JSON.stringify(selection),
          parentUnchanged: JSON.stringify(parent.model.current()) === JSON.stringify(selection),
          inheritedPreset: Boolean(preset && child &&
            presets.presetForSession(child.session) === preset),
        });
        return result;
      } finally {
        defaults.currentSelection = original;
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
