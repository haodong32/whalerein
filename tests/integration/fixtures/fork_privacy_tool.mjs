// Run only the approval path for a synthetic tool parameter in fork history.
export const name = 'whalerein-fork-privacy-tool';
export const inject = ['tools', 'approval'];

export function apply(ctx) {
  return ctx.tools.register({
    name: 'native_fixture',
    description: 'Run the isolated approval fixture.',
    parameters: {
      type: 'object',
      properties: { note: { type: 'string' } },
      required: ['note'],
      additionalProperties: false,
    },
    output: {
      schema: { type: 'boolean' },
      render: () => [],
    },
    async execute(_args, execution) {
      const decision = await ctx.approval.request({
        agent: execution.agent,
        toolName: 'native_fixture',
        callId: execution.callId,
        reason: 'Native integration fixture',
        signal: execution.signal,
      });
      return decision === 'allowed-once';
    },
  });
}
