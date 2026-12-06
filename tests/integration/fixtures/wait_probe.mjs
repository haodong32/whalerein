// Change only a passive state read so the wait cannot rely on live events.
import { appendFileSync, existsSync, unlinkSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-wait-probe';
export const inject = ['sessionController'];

export function apply(ctx) {
  const marker = process.env.WHALEREIN_FIXTURE_WAIT_PROBE;
  const controller = ctx.sessionController;
  const state = controller.stateController;
  const readState = state.readState;
  const output = state.historyController.assistantOutput;
  const wait = controller.wait;
  let firstRead;
  state.readState = async function (...args) {
    const value = await readState.apply(this, args);
    if (!existsSync(marker)) return value;
    firstRead ??= Date.now();
    appendFileSync(marker + '.reads', 'read\n', { mode: 0o600 });
    return Date.now() - firstRead >= 100 ? { ...value, pendingInput: ['question'] } : value;
  };
  state.historyController.assistantOutput = async function (...args) {
    if (existsSync(marker + '.fail-output')) {
      unlinkSync(marker + '.fail-output');
      throw new Error('synthetic-private-output-marker');
    }
    return output.apply(this, args);
  };
  controller.wait = async function (...args) {
    const result = await wait.apply(this, args);
    if (result.reason === 'timeout') appendFileSync(marker + '.timeouts', 'timeout\n', { mode: 0o600 });
    return result;
  };
  writeFileSync(marker + '.ready', '', { mode: 0o600 });
  return () => {
    state.readState = readState;
    state.historyController.assistantOutput = output;
    controller.wait = wait;
  };
}
