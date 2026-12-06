// Observe the native boundary without recording session IDs or request arguments.
import { appendFileSync } from 'node:fs';

export const name = 'whalerein-source-counters';
export const inject = ['sessionController'];

export function apply(ctx) {
  const file = process.env.WHALEREIN_FIXTURE_SOURCE_COUNTERS;
  if (!file) throw new Error('Source counter path is required');
  ctx.effect(() => {
    const controller = ctx.sessionController;
    const create = controller.create;
    appendFileSync(file, '', { mode: 0o600 });
    const observedCreate = function (...args) {
      appendFileSync(file, 'create\n');
      return create.apply(this, args);
    };
    controller.create = observedCreate;
    return () => {
      if (controller.create === observedCreate) controller.create = create;
    };
  });
}
