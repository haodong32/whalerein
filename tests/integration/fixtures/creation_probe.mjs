// Prepare a real DSH workspace and observe native creation after placement.
import { appendFileSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-creation-probe';
export const inject = ['sessionController', 'workspaceController', 'workspaceRegistry', 'agentPresets', 'sessions'];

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
  const observedList = async function (...args) {
    await prepare();
    return originalList.apply(this, args);
  };
  const observedCreate = async function (...args) {
    const workspaceId = await prepare();
    const result = await originalCreate.apply(this, args);
    const native = ctx.sessions.get(result.sessionId);
    const workspace = ctx.workspaceRegistry.get(workspaceId);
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
