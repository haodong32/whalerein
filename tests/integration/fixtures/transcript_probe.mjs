// Deterministic tools and content-free observations at the pinned DSH boundary.
import { createHash } from 'node:crypto';
import { appendFileSync, existsSync, readFileSync, realpathSync, unlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { setTimeout as delay } from 'node:timers/promises';

const installed = createRequire(realpathSync(process.argv[1]));
const { BlockAssembler, createUserMessage, createAssistantMessage } = await import(installed.resolve('@deepseek-ai/dsh-llm'));

export const name = 'whalerein-transcript-probe';
export const inject = ['tools', 'attachments', 'sessionController', 'agents', 'sessions'];

const digest = text => createHash('sha256').update(text).digest('hex');
const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==', 'base64');
const fileBytes = Buffer.from('whalerein native fixture file bytes');

function assemblerFacts() {
  const corrected = new BlockAssembler();
  corrected.push({ type: 'block-start', index: 0, blockType: 'text' });
  corrected.push({ type: 'text-delta', index: 0, text: 'native delta prefix' });
  corrected.push({ type: 'block-end', index: 0, block: { type: 'text', text: 'native corrected block' } });
  corrected.push({ type: 'text-delta', index: 0, text: 'ignored after block end' });

  const ordered = new BlockAssembler();
  ordered.push({ type: 'block-start', index: 0, blockType: 'reasoning' });
  ordered.push({ type: 'block-start', index: 1, blockType: 'text' });
  ordered.push({ type: 'reasoning-delta', index: 0, text: 'native reasoning' });
  ordered.push({ type: 'text-delta', index: 1, text: 'native answer' });
  ordered.push({ type: 'block-end', index: 1, block: { type: 'text', text: 'native answer' } });
  ordered.push({ type: 'block-end', index: 0, block: { type: 'reasoning', text: 'native reasoning' } });
  const shape = ({ type, text }) => ({ type, textDigest: digest(text) });
  return { corrected: corrected.blocks().map(shape), ordered: ordered.blocks().map(shape) };
}

async function seedCompactionHistory(ctx, session, turns) {
  const boundary = session.snapshotEvents().filter(event => event.type === 'turn/start').at(-1)
  const base = (boundary?.data.turn ?? 0) + 1
  for (let index = 0; index < turns; index++) {
    const turn = base + index
    session.append('turn/start', { turn })
    session.append('step/start', { turn, step: 1 })
    session.append('user/message', createUserMessage({
      content: [{ type: 'text', text: `native history fixture ${index}` }], source: { kind: 'user' },
    }), { surfaceOp: 'append' })
    session.append('assistant/message', {
      turn, step: 1, stream: [],
      message: createAssistantMessage({
        content: [{ type: 'text', text: 'native history reply' }],
        source: { provider: 'deepseek', model: 'deepseek-flash' },
      }),
    }, { surfaceOp: 'append' })
    session.append('step/end', { turn, step: 1 })
    session.append('turn/end', { turn, reason: { kind: 'completed' } })
  }
  await ctx.sessions.flush(session)
  return turns * 6
}

async function runCompaction(ctx, agent, turns) {
  const commands = ctx.get('commands')
  if (!agent || typeof commands?.execute !== 'function') throw new Error('Native command service is unavailable')
  const seeded = await seedCompactionHistory(ctx, agent.session, turns)
  const before = agent.session.seq - 1
  const invalid = await commands.execute(agent, '/compact unexpected-fixture-argument', [], AbortSignal.timeout(60_000))
  const valid = await commands.execute(agent, '/compact', [], AbortSignal.timeout(60_000))
  return { before, seeded, failure: invalid?.result?.kind, success: valid?.result?.kind }
}

export function apply(ctx) {
  const target = process.env.WHALEREIN_FIXTURE_TRANSCRIPT;
  if (!target) throw new Error('Transcript probe path is required');
  const record = (name, value) => appendFileSync(target + name, JSON.stringify(value) + '\n', { mode: 0o600 });
  writeFileSync(target + '.assembler', JSON.stringify(assemblerFacts()), { mode: 0o600 });
  const release = [];
  release.push(ctx.on('agent/assistant-stream', ({ frame }) => {
    if (frame?.type !== 'chunk') return;
    const chunk = frame.chunk;
    record('.frames', {
      kind: chunk?.type ?? null,
      block: chunk?.blockType ?? chunk?.block?.type ?? null,
      index: chunk?.index ?? null,
    });
  }, { global: true }));
  function registerInteger(name, execute) {
    release.push(ctx.tools.register({
      name,
      description: 'Run the deterministic native transcript tool.',
      parameters: {},
      isConcurrencySafe: () => true,
      output: { schema: { type: 'integer' }, render: (_args, value) => [{ type: 'text', text: String(value) }] },
      execute,
    }));
  }
  registerInteger('native_fixture_parallel_a', async () => {
    const started = Date.now();
    await delay(600);
    record('.tools', { tool: 'a', started, finished: Date.now() });
    return 11;
  });
  registerInteger('native_fixture_parallel_b', async () => {
    const started = Date.now();
    record('.tools', { tool: 'b', started, finished: Date.now() });
    throw new Error('native fixture failure');
  });
  registerInteger('native_fixture_bulk', async () => 1);
  const readFile = ctx.attachments.readFileStream;
  const observedFile = async function* (reference, signal) {
    const gate = target + '.hold-download';
    if (existsSync(gate)) {
      record('.download', { entered: true });
      const deadline = Date.now() + 20_000;
      while (existsSync(gate)) {
        if (Date.now() >= deadline) throw new Error('Fixture download hold expired');
        await delay(20, undefined, { signal });
      }
    }
    yield* readFile.call(this, reference, signal);
  };
  ctx.attachments.readFileStream = observedFile;
  release.push(() => {
    if (ctx.attachments.readFileStream === observedFile) ctx.attachments.readFileStream = readFile;
  });
  release.push(ctx.tools.register({
    name: 'native_fixture_attachment',
    description: 'Store a fixture image and exact file.',
    parameters: {},
    output: {
      schema: { type: 'object', additionalProperties: true },
      render: (_args, { image, file }) => [
        ...(image ? [{ type: 'image', attachment: image }] : []), { type: 'file', attachment: file },
      ],
    },
    async execute() {
      const description = target + '.download-file';
      if (existsSync(description)) {
        const { size, seed, name } = JSON.parse(readFileSync(description, 'utf8'));
        unlinkSync(description);
        if (!Number.isSafeInteger(size) || size < 1 || size > 4 * 1024 * 1024) {
          throw new Error('Fixture file size is outside the requested range');
        }
        const data = Buffer.alloc(size);
        for (let i = 0; i < size; ++i) data[i] = (seed * 131 + i * 17 + ((i >> 8) * 7)) & 255;
        return { file: await ctx.attachments.saveFile({ data, name }) };
      }
      return {
        image: await ctx.attachments.saveImage({ data: png, mediaType: 'image/png', name: 'native-fixture.png' }),
        file: await ctx.attachments.saveFile({ data: fileBytes, name: 'native-fixture.bin' }),
      };
    },
  }));
  const controller = ctx.sessionController;
  const originalState = controller.state;
  const observedState = async function (...args) {
    const action = target + '.action';
    if (existsSync(action)) {
      const { kind, image, file, turns } = JSON.parse(readFileSync(action, 'utf8'));
      unlinkSync(action);
      if (kind === 'store') {
        const empty = await ctx.attachments.saveFile({ data: Buffer.alloc(0), name: 'empty.bin' });
        const exact = await ctx.attachments.saveFile({ data: Buffer.from('native exact fixture bytes'), name: 'exact.bin' });
        record('.stored', { empty, exact });
      } else if (kind === 'remove') {
        // The test supplies only descriptors from this fixture's committed
        // tool result. Resolve paths through the owning attachment service.
        unlinkSync(ctx.attachments.imageHostPath(image));
        unlinkSync(ctx.attachments.fileHostPath(file));
        record('.removed', { image: true, file: true });
      } else if (kind === 'context-inbox') {
        const agent = ctx.agents.get(args[0].sessionId);
        agent.inbox.append('next-step', createUserMessage({
          content: [{ type: 'text', text: 'synthetic time context' }],
          source: { kind: 'time-context', form: 'snapshot', sections: [{ name: 'time-context', text: 'synthetic time context' }] },
        }));
      } else if (kind === 'context-history') {
        const agent = ctx.agents.get(args[0].sessionId);
        for (const source of [{ kind: 'fixture-unknown-context', form: 'notice' }, {}]) {
          agent.session.append('user/message', createUserMessage({
            content: [{ type: 'text', text: 'synthetic unclassified context' }], source,
          }), { surfaceOp: 'append' });
        }
      } else if (kind === 'compact') {
        const agent = ctx.agents.get(args[0].sessionId);
        void runCompaction(ctx, agent, turns ?? 0).then(
          result => record('.commands', result),
          () => record('.commands', { failed: true }),
        );
      } else {
        throw new Error('Unknown fixture transcript action');
      }
    }
    return originalState.apply(this, args);
  };
  controller.state = observedState;
  release.push(() => {
    if (controller.state === observedState) controller.state = originalState;
  });
  return () => { for (const dispose of release.reverse()) dispose(); };
}
