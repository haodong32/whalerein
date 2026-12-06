// Record only the native decision and whether the protected fixture ran.
import { appendFileSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-native-approval-tool';
export const inject = ['tools', 'approval'];

export function apply(ctx) {
  const facts = process.env.WHALEREIN_FIXTURE_APPROVAL_FACTS;
  writeFileSync(facts, '', { mode: 0o600 });
  return ctx.tools.register({
    name: 'native_fixture',
    description: 'Run the isolated approval fixture.',
    parameters: {
      type: 'object',
      properties: { note: { type: 'string' } },
      additionalProperties: false,
    },
    output: {
      schema: { type: 'boolean' },
      render: () => [],
    },
    async execute(args, execution) {
      const reason = process.env.WHALEREIN_FIXTURE_LONG_APPROVAL_REASON === '1'
        ? 'Synthetic approval review. '.repeat(100) + (args.note ?? '')
        : 'Native integration fixture';
      const decision = await ctx.approval.request({
        agent: execution.agent,
        toolName: 'native_fixture',
        callId: execution.callId,
        reason,
        signal: execution.signal,
      });
      const effect = decision === 'allowed-once' && !execution.signal.aborted;
      appendFileSync(facts, JSON.stringify({ decision, effect }) + '\n');
      return effect;
    },
  });
}
