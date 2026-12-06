// Change only a passive state read so the wait cannot rely on live events.
import { appendFileSync, existsSync, unlinkSync, writeFileSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';

export const name = 'whalerein-wait-probe';
export const inject = ['sessionController', 'agents', 'userQuestions'];

export function apply(ctx) {
  const marker = process.env.WHALEREIN_FIXTURE_WAIT_PROBE;
  const controller = ctx.sessionController;
  const state = controller.stateController;
  const readState = state.readState;
  const sessionState = controller.state;
  const output = state.historyController.assistantOutput;
  const wait = controller.wait;
  const record = (name, value = '') => writeFileSync(marker + '.' + name, JSON.stringify(value), { mode: 0o600 });
  function consume(name) {
    const file = marker + '.' + name;
    if (!existsSync(file)) return false;
    unlinkSync(file);
    return true;
  }
  function waitForAbort(signal) {
    signal.throwIfAborted();
    return new Promise((_, reject) =>
      signal.addEventListener('abort', () => reject(signal.reason), { once: true }));
  }
  let firstRead;
  const stop = new AbortController();
  controller.state = async function (...args) {
    if (consume('expiring-question')) {
      const agent = ctx.agents.get(args[0].sessionId);
      void ctx.userQuestions.askTimed({
        agent, signal: stop.signal,
        questions: [{ id: 'fixture-expiry', question: 'Fixture', options: [{ label: 'Yes' }] }],
      }, 'fixture-wait-expiry', 6_000).then(
        result => record('question-expiry', result.pending === true),
        () => record('question-expiry', false),
      );
    }
    if (consume('reused-question')) {
      const agent = ctx.agents.get(args[0].sessionId);
      void ctx.userQuestions.ask({
        agent, signal: stop.signal, wait: { callId: 'fixture-reused-call', timed: false },
        questions: [{ id: 'fixture-reused-question', question: 'Fixture', options: [{ label: 'Yes' }, { label: 'No' }] }],
      }).then(
        result => record('question-answer', result.answers?.[0]?.selected?.[0] ?? null),
        () => record('question-answer', null),
      );
    }
    return sessionState.apply(this, args);
  };
  state.readState = async function (...args) {
    if (existsSync(marker + '.no-state')) return waitForAbort(args[1]);
    let value = await readState.apply(this, args);
    if (existsSync(marker + '.hide-approval')) {
      value = { ...value, pendingInput: (value.pendingInput ?? []).filter(input => input !== 'approval') };
    }
    if (!existsSync(marker)) return value;
    firstRead ??= Date.now();
    appendFileSync(marker + '.reads', 'read\n', { mode: 0o600 });
    return Date.now() - firstRead >= 100 ? { ...value, pendingInput: ['question'] } : value;
  };
  state.historyController.assistantOutput = async function (...args) {
    if (consume('oversized-output')) return { fixture: "x".repeat(8 * 1024 * 1024) };
    if (consume('fail-output')) {
      throw new Error('synthetic-private-output-marker');
    }
    if (consume('hold-output')) {
      record('output-entered');
      try {
        await waitForAbort(args.at(-1));
      } finally {
        record('output-aborted');
      }
    }
    return output.apply(this, args);
  };
  controller.wait = async function (...args) {
    if (consume('late-idle')) {
      const [request, signal] = args;
      const original = await sessionState.call(this, { sessionId: request.sessionId }, signal);
      const aborted = () => record('late-aborted');
      signal.addEventListener('abort', aborted, { once: true });
      if (signal.aborted) aborted();
      record('late-entered');
      try {
        const deadline = Date.now() + 15_000;
        // Let this old native invocation return idle even after its abort.
        // The replacement channel must continue waiting for the real state.
        while (!existsSync(marker + '.late-release')) {
          if (Date.now() >= deadline) throw new Error('Late wait fixture was not released');
          await delay(20, undefined, { signal: stop.signal });
        }
        record('late-returned');
        return { reason: 'idle', state: { ...original, running: false }, output: { records: [] } };
      } finally {
        signal.removeEventListener('abort', aborted);
      }
    }
    if (consume('maintenance')) {
      const { sessionId } = args[0];
      const agent = ctx.agents.get(sessionId);
      const gate = Promise.withResolvers();
      const maintenance = agent.runMaintenance(() => gate.promise);
      try {
        const { active, running } = await controller.state({ sessionId }, args[1]);
        let premature = false;
        const waiting = wait.apply(this, args).then(result => {
          premature = true;
          return result;
        });
        await delay(150);
        record('maintenance-facts', { active, running, premature });
        gate.resolve();
        return await waiting;
      } finally {
        gate.resolve();
        await maintenance;
      }
    }
    try {
      appendFileSync(marker + '.observations', 'started\n', { mode: 0o600 });
      if (consume('source-unauthorized')) {
        const error = new Error('private fixture detail');
        error.code = 'gateway/unauthorized';
        throw error;
      }
      const result = await wait.apply(this, args);
      if (result.reason === 'timeout') appendFileSync(marker + '.timeouts', 'timeout\n', { mode: 0o600 });
      return result;
    } catch (error) {
      if (consume('no-state')) record('state-error', error.code === 'session/wait-timeout');
      if (args[1]?.aborted) appendFileSync(marker + '.observations', 'cancelled\n', { mode: 0o600 });
      throw error;
    }
  };
  writeFileSync(marker + '.ready', '', { mode: 0o600 });
  return () => {
    stop.abort();
    controller.state = sessionState;
    state.readState = readState;
    state.historyController.assistantOutput = output;
    controller.wait = wait;
  };
}
