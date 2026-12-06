// Change only a passive state read so the wait cannot rely on live events.
import { appendFileSync, existsSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-wait-probe';
export const inject = ['sessionController'];

export function apply(ctx) {
  const marker = process.env.WHALEREIN_FIXTURE_WAIT_PROBE;
  const state = ctx.sessionController.stateController;
  const readState = state.readState;
  let firstRead;
  state.readState = async function (...args) {
    const value = await readState.apply(this, args);
    if (!existsSync(marker)) return value;
    firstRead ??= Date.now();
    appendFileSync(marker + '.reads', 'read\n', { mode: 0o600 });
    return Date.now() - firstRead >= 100 ? { ...value, pendingInput: ['question'] } : value;
  };
  writeFileSync(marker + '.ready', '', { mode: 0o600 });
  return () => { state.readState = readState; };
}
