// Exercise remote queue controls against the active native inbox.
import { existsSync, readFileSync, realpathSync, unlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { setTimeout as delay } from 'node:timers/promises';

const installed = createRequire(realpathSync(process.argv[1]));
const { createSystemMessage, createUserMessage } = await import(installed.resolve('@deepseek-ai/dsh-llm'));
const { RemoteError } = await import(installed.resolve('@deepseek-ai/dsh-typert-protocol'));

export const name = 'whalerein-queue-context-probe';
export const inject = ['agents', 'sessionController'];

function observeAbortSteer(agent, marker) {
  const step = agent.step;
  agent.step = async function (...args) {
    agent.step = step;
    const signal = this.phase.abort.signal;
    try {
      return await step.apply(this, args);
    } finally {
      if (signal.aborted) {
        // Keep the cancelled turn open after the real step exits so the
        // next remote send reaches the native wake-up decision during abort.
        writeFileSync(marker + '.step-aborted', '', { mode: 0o600 });
        const deadline = Date.now() + 25_000;
        while (existsSync(marker + '.hold-abort')) {
          if (Date.now() >= deadline) throw new Error('Fixture aborted step timed out');
          await delay(20);
        }
      }
    }
  };
  const steer = agent.steer;
  agent.steer = function (message) {
    agent.steer = steer;
    const phase = this.phase;
    const aborted = phase.kind !== 'idle' && phase.abort.signal.aborted;
    steer.call(this, message);
    const nextTurn = this.inbox.nextTurn.some(item => item.id === message.id);
    writeFileSync(marker + '.steered', JSON.stringify({ aborted, nextTurn }), { mode: 0o600 });
  };
}

export function apply(ctx) {
  const marker = process.env.WHALEREIN_FIXTURE_QUEUE_CONTEXT;
  if (!marker) throw new Error('Queue context fixture path is required');
  ctx.effect(() => {
    const controller = ctx.sessionController;
    const state = controller.state;
    const removeLocal = marker + '.remove-local';
    const observedState = function (request, ...args) {
      if (existsSync(removeLocal)) {
        const itemId = readFileSync(removeLocal, 'utf8');
        unlinkSync(removeLocal);
        const agent = ctx.agents.get(request.sessionId);
        if (!agent?.inbox.nextTurn.some(item => item.id === itemId)) {
          throw new Error('Fixture requires a pending next-turn item');
        }
        // A local inbox producer does not acquire the App Server mutation lock.
        agent.inbox.remove(itemId);
      }
      if (existsSync(marker)) {
        const agent = ctx.agents.get(request.sessionId);
        if (!agent) throw new Error('Fixture requires an active Agent');
        const kind = readFileSync(marker, 'utf8');
        unlinkSync(marker);
        if (kind === 'observe-abort-steer') {
          observeAbortSteer(agent, marker);
        } else if (kind === 'fail-promotion') {
          const steer = agent.steer;
          agent.steer = function () {
            agent.steer = steer;
            // DSH has already removed the selected occurrence at this point.
            throw new RemoteError('session/steer-unavailable', 'Fixture promotion failed', {});
          };
        } else if (kind === 'system') {
          agent.inbox.append('next-turn', createSystemMessage('synthetic privileged content'));
        } else if (kind === 'context') {
          const text = 'synthetic hidden context';
          agent.inbox.append('next-step', createUserMessage({
            content: [{ type: 'text', text }],
            source: { kind: 'time-context', form: 'snapshot', sections: [{ name: 'time-context', text }] },
          }));
        } else {
          throw new Error('Unknown fixture queue context');
        }
      }
      return state.call(this, request, ...args);
    };
    controller.state = observedState;
    return () => {
      if (controller.state === observedState) controller.state = state;
    };
  });
}
