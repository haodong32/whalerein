// Observe the native boundary without recording session IDs or request arguments.
import { appendFileSync, existsSync, unlinkSync } from 'node:fs';

export const name = 'whalerein-source-counters';
export const inject = ['sessionController'];

export function apply(ctx) {
  const file = process.env.WHALEREIN_FIXTURE_SOURCE_COUNTERS;
  if (!file) throw new Error('Source counter path is required');
  ctx.effect(() => {
    const controller = ctx.sessionController;
    const create = controller.create;
    const list = controller.list;
    const failList = file + ".fail-list";
    appendFileSync(file, '', { mode: 0o600 });
    const observedCreate = function (...args) {
      appendFileSync(file, 'create\n');
      return create.apply(this, args);
    };
    const observedList = function (...args) {
      if (existsSync(failList)) {
        unlinkSync(failList);
        throw new Error('Fixture inventory read failed');
      }
      return list.apply(this, args);
    };
    controller.create = observedCreate;
    controller.list = observedList;
    return () => {
      if (controller.create === observedCreate) controller.create = create;
      if (controller.list === observedList) controller.list = list;
    };
  });
}
