// Place genuine DSH context in an active inbox so the remote mutation guard
// is exercised against the native queue projection.
import { existsSync, readFileSync, realpathSync, unlinkSync } from 'node:fs';
import { createRequire } from 'node:module';

const installed = createRequire(realpathSync(process.argv[1]));
const { createSystemMessage, createUserMessage } = await import(installed.resolve('@deepseek-ai/dsh-llm'));

export const name = 'whalerein-queue-context-probe';
export const inject = ['agents', 'sessionController'];

export function apply(ctx) {
  const marker = process.env.WHALEREIN_FIXTURE_QUEUE_CONTEXT;
  if (!marker) throw new Error('Queue context fixture path is required');
  ctx.effect(() => {
    const controller = ctx.sessionController;
    const state = controller.state;
    const observedState = function (request, ...args) {
      if (existsSync(marker)) {
        const agent = ctx.agents.get(request.sessionId);
        if (!agent) throw new Error('Fixture requires an active Agent');
        const kind = readFileSync(marker, 'utf8');
        unlinkSync(marker);
        if (kind === 'system') {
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
