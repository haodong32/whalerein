// Submit native questions with a local provider that stays active until the
// App Server resolves the question or aborts the original caller.
import { appendFileSync, existsSync, readFileSync, realpathSync, unlinkSync, writeFileSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';
import { createRequire } from 'node:module';
import { randomUUID } from 'node:crypto';

export const name = 'whalerein-question-probe';
export const inject = ['sessionController', 'agents', 'userQuestions'];

const custom = { selected: [], custom: 'Fixture custom' };
const choices = {
  unknown: { selected: ['Unknown'] },
  duplicate: { selected: ['Yes', 'Yes'] },
  multiple: { selected: ['Yes', 'No'] },
  custom,
  'approval-custom': custom,
};

// DSH 0.2.2 exposes agents.roots()/isOwnedBy() and accepts parentAgent on
// create(). DSH 0.3 removes those helpers; derive the same fixture facts from
// the public registry list/get and the durable parentSession lineage instead.
function liveRoots(ctx) {
  if (typeof ctx.agents.roots === 'function') return ctx.agents.roots();
  if (typeof ctx.agents.list !== 'function') return [];
  return ctx.agents.list().filter(agent => {
    const header = agent?.session?.header;
    return !header?.parentSession && header?.origin !== 'subagent';
  });
}

function isLiveRoot(ctx, agent) {
  return agent != null && liveRoots(ctx).includes(agent);
}

function isOwnedBy(ctx, agent, parent) {
  if (typeof ctx.agents.isOwnedBy === 'function') {
    return ctx.agents.isOwnedBy(agent.id, parent);
  }
  if (typeof ctx.agents.get !== 'function') return false;
  const parentAgent = ctx.agents.get(parent.session.id);
  if (!parentAgent) return false;
  const seen = new Set();
  let current = agent;
  while (current && !seen.has(current.id)) {
    if (current === parentAgent || current.id === parentAgent.id) return true;
    seen.add(current.id);
    const parentSession = current.session?.header?.parentSession;
    if (!parentSession) return false;
    current = ctx.agents.get(parentSession);
  }
  return false;
}

async function nativeRootFacts(ctx, agent) {
  if (!isLiveRoot(ctx, agent)) throw new Error('Fixture caller is not the live root');
  const question = { id: 'fixture-root', question: 'Fixture root question', options: [{ label: 'Yes' }] };
  let observed = 0;
  const dispose = ctx.on('user-questions/request', (request, next) => {
    if (request.agent !== agent || request.questions[0]?.id !== question.id) return next();
    observed++;
    return Promise.resolve({ answers: [{ id: question.id, selected: ['Yes'] }] });
  }, { global: true, prepend: true });
  try {
    const reply = await ctx.userQuestions.ask({ agent, questions: [question] });
    const absentContinued = ctx.userQuestions.answer(agent, 'absent-fixture-call', { answers: [] });
    let stale;
    try {
      ctx.userQuestions.answer({ id: agent.id }, 'absent-fixture-call', { answers: [] });
    } catch (error) {
      stale = error.code;
    }
    return { observed, answered: reply.answers[0].selected[0] === 'Yes', absentContinued, stale };
  } finally {
    dispose();
  }
}

export function apply(ctx) {
  const marker = process.env.WHALEREIN_FIXTURE_QUESTION_PROBE;
  const controller = ctx.sessionController;
  const state = controller.state;
  const projections = controller.projections;
  const attachWait = ctx.userQuestions.attachWait;
  const answer = ctx.userQuestions.answer;
  const stop = new AbortController();
  const requests = new WeakMap();
  const retainedAgents = [];
  const managedRoots = new Map();
  function managedProjection(query, signal) {
    const entry = managedRoots.get(query.sessionId);
    if (!entry?.synthetic) return projections.call(this, query, signal);
    return Promise.resolve({ kind: 'sequenced', values: { userQuestions: {
      active: [{ callId: 'fixture-continued', state: 'continued',
        questions: [{ id: 'q1', question: 'Fixture', options: [{ label: 'Yes' }] }] }],
      settled: [],
    } } });
  }
  controller.projections = managedProjection;

  async function manageRoot(command) {
    const sessionId = command.sessionId;
    if (command.action === 'replace') {
      const entry = managedRoots.get(sessionId);
      const before = entry.handle.agent;
      await entry.handle.dispose();
      entry.handle = await ctx.agents.resume({
        resumeSessionId: sessionId, agentOptions: entry.options, setup: entry.setup,
      });
      return { replaced: before !== entry.handle.agent && isLiveRoot(ctx, entry.handle.agent) };
    }
    const installed = createRequire(realpathSync(process.argv[1]));
    const { installModelSelection } = await import(installed.resolve('@deepseek-ai/dsh-agent'));
    const defaults = ctx.get('agentDefaultModel');
    const presets = ctx.get('agentPresets');
    const preset = (await presets.resolve()).id;
    const options = {
      get provider() { return defaults.currentSelection().provider; },
      get model() { return defaults.currentSelection().model; },
      get reasoningEffort() { return defaults.currentSelection().reasoningEffort; },
    };
    const setup = async agentCtx => {
      installModelSelection(agentCtx);
      await presets.mount(agentCtx, preset);
    };
    const handle = await ctx.agents.create({
      sessionId, agentOptions: options, setup, meta: { cwd: process.cwd(), agentPreset: preset },
    });
    managedRoots.set(sessionId, { handle, options, setup, synthetic: command.synthetic });
    return { created: isLiveRoot(ctx, handle.agent) };
  }
  async function probeLineage(parent, mode) {
    const sessionId = `fixture-lineage-${randomUUID()}`;
    const created = await ctx.agents.create({
      sessionId,
      ...(typeof ctx.agents.roots === 'function' ? { parentAgent: parent } : {}),
      meta: { cwd: process.cwd(), parentSession: String(parent.session.id), origin: 'subagent' },
    });
    if (mode === 'resumed') {
      await created.dispose();
      const resumed = await ctx.agents.resume({ resumeSessionId: sessionId });
      retainedAgents.push(resumed);
      const { agent } = resumed;
      return { sessionId, isRoot: isLiveRoot(ctx, agent),
        hasParent: agent.session.header.parentSession === parent.session.id };
    }
    retainedAgents.push(created);
    const { agent } = created;
    let code;
    try {
      await ctx.userQuestions.ask({ agent, questions: [{ id: 'fixture-owned', question: 'Fixture owned child' }] });
    } catch (error) {
      code = error.code;
    }
    return { sessionId, owned: isOwnedBy(ctx, agent, parent), isRoot: isLiveRoot(ctx, agent), code };
  }
  ctx.userQuestions.attachWait = function (agent, callId, signal) {
    appendFileSync(marker + '.answer-calls', 'open\n', { mode: 0o600 });
    const facts = requests.get(agent);
    if (facts) facts.nativeClaims++;
    const iterator = attachWait.call(this, agent, callId, signal);
    const held = marker + '.claim-held';
    const hold = existsSync(marker + '.hold-claim');
    const events = marker + '.claim-events';
    return (async function* () {
      let acquired = false;
      try {
        const first = await iterator.next();
        if (first.done) return;
        acquired = true;
        appendFileSync(events, 'acquired\n', { mode: 0o600 });
        if (hold) {
          // Hold after native acquisition so cancellation has to release
          // the actual waiter. A race can explicitly let it proceed.
          writeFileSync(held, '', { mode: 0o600 });
          while (!existsSync(marker + '.release-claim')) {
            await delay(20, undefined, { signal });
          }
          signal.throwIfAborted();
        }
        yield first.value;
      } finally {
        await iterator.return?.();
        if (acquired) appendFileSync(events, 'released\n', { mode: 0o600 });
        if (hold && existsSync(held)) unlinkSync(held);
      }
    })();
  };
  ctx.userQuestions.answer = function (...args) {
    appendFileSync(marker + '.answer-calls', 'continued\n', { mode: 0o600 });
    const gate = marker + '.hold-continued';
    if (!existsSync(gate)) return answer.apply(this, args);
    return (async () => {
      const held = marker + '.continued-held';
      writeFileSync(held, '', { mode: 0o600 });
      try {
        while (existsSync(gate)) await delay(20, undefined, { signal: stop.signal });
        return answer.apply(this, args);
      } finally {
        if (existsSync(held)) unlinkSync(held);
      }
    })();
  };
  const dispose = ctx.on('user-questions/request', (request, next) => {
    const local = marker + '.local-timed';
    if (request.wait?.timed && existsSync(local)) {
      const { sessionId, callId } = JSON.parse(readFileSync(local, 'utf8'));
      if (String(request.agent.session.id) === sessionId && request.wait.callId === callId) {
        // A real competing provider remains pending until the test observes
        // that the cancelled remote command has released the native waiter.
        appendFileSync(local + '.calls', 'requested\n', { mode: 0o600 });
        return (async () => {
          while (!existsSync(local + '.release')) {
            await delay(20, undefined, { signal: request.signal });
          }
          request.signal.throwIfAborted();
          return { answers: [{ id: request.questions[0].id, selected: ['No'] }] };
        })();
      }
    }
    const facts = requests.get(request.agent);
    if (!facts || request.questions?.[0]?.id !== facts.firstId) return next();
    facts.localCalls++;
    if (facts.shape) {
      return Promise.resolve({ answers: [{ id: request.questions[0].id, ...choices[facts.shape] }] });
    }
    return new Promise((_, reject) => {
      function aborted() {
        facts.localAborted++;
        reject(request.signal.reason);
      }
      if (request.signal.aborted) aborted();
      else request.signal.addEventListener('abort', aborted, { once: true });
    });
  }, { global: true, prepend: true });

  controller.state = async function (...args) {
    const control = marker + '.managed';
    if (existsSync(control)) {
      const command = JSON.parse(readFileSync(control, 'utf8'));
      if (command.trigger === args[0]?.sessionId) {
        unlinkSync(control);
        const result = await manageRoot(command);
        writeFileSync(control + '-facts', JSON.stringify(result), { mode: 0o600 });
      }
    }
    const root = marker + '.root';
    if (existsSync(root) && readFileSync(root, 'utf8') === args[0]?.sessionId) {
      unlinkSync(root);
      const facts = await nativeRootFacts(ctx, ctx.agents.get(args[0].sessionId));
      writeFileSync(root + '-facts', JSON.stringify(facts), { mode: 0o600 });
    }
    const lineage = marker + '.lineage';
    if (existsSync(lineage)) {
      const { parent, mode } = JSON.parse(readFileSync(lineage, 'utf8'));
      if (parent === args[0]?.sessionId) {
        unlinkSync(lineage);
        const facts = await probeLineage(ctx.agents.get(parent), mode);
        writeFileSync(lineage + '-facts', JSON.stringify(facts), { mode: 0o600 });
      }
    }
    const continuedFile = marker + '.continued-answer';
    if (existsSync(continuedFile)) {
      const shape = readFileSync(continuedFile, 'utf8');
      unlinkSync(continuedFile);
      const agent = ctx.agents.get(args[0].sessionId);
      const [question] = ctx.userQuestions.continued(agent);
      const answer = { answers: [{ id: question.questions[0].id, ...choices[shape] }] };
      const accepted = ctx.userQuestions.answer(agent, question.callId, answer);
      writeFileSync(marker + '.continued-facts', JSON.stringify({ accepted }), { mode: 0o600 });
    }
    const kindFile = marker + '.ask';
    if (existsSync(kindFile)) {
      const { kind, shape, prompts, expected } = JSON.parse(readFileSync(kindFile, 'utf8'));
      unlinkSync(kindFile);
      const agent = ctx.agents.get(args[0].sessionId);
      const facts = { shape, firstId: prompts?.[0]?.id ?? 'fixture-context', localCalls: 0, localAborted: 0, nativeClaims: 0 };
      requests.set(agent, facts);
      const intent = kind === 'approval'
        ? { kind, approve: 'Allow', reject: 'Deny', subject: { name: 'Fixture' },
            display: { question: { en: 'Fixture display' } } }
        : { kind: 'plan-review', approve: 'Allow', callId: 'plan-call' };
      const question = {
        id: 'fixture-context',
        question: 'Fixture',
        detail: 'Fixture detail',
        header: 'Fixture header',
        options: [
          { label: 'Allow', description: 'Allow fixture' },
          { label: 'Deny', description: 'Deny fixture' },
        ],
        intent,
      };
      function complete(answers = []) {
        requests.delete(agent);
        const [answer] = answers;
        const result = shape
          ? { accepted: Boolean(answer), selectedCount: answer?.selected.length, customPresent: answer?.custom !== undefined }
          : { selected: answer?.selected[0] ?? null, localCalls: facts.localCalls,
              localAborted: facts.localAborted, nativeClaims: facts.nativeClaims };
        if (expected) result.answersMatch = JSON.stringify(answers) === JSON.stringify(expected);
        writeFileSync(marker + '.facts', JSON.stringify(result), { mode: 0o600 });
      }
      if (shape) {
        question.options = [{ label: 'Yes' }, { label: 'No' }];
        question.intent = shape === 'approval-custom' ? { kind: 'approval', approve: 'Yes', reject: 'No' } : undefined;
      }
      const request = { agent, signal: stop.signal, questions: prompts ?? [question] };
      if (kind === 'timed') {
        // This fixture is the independent caller. Record its native call and
        // accepted answer so the App Server can require durable settlement.
        const installed = createRequire(realpathSync(process.argv[1]));
        const { createUserMessage } = await import(installed.resolve('@deepseek-ai/dsh-llm'));
        const callId = 'fixture-independent-question';
        // Persist the forwarded call independently from the current model
        // request header. While it is open the App Server lists its live guard.
        agent.session.append('tool/ptc-dispatch', {
          rootCallId: 'fixture-parent', parentCallId: 'fixture-parent',
          subCallId: callId, name: 'ask_user_question', isError: false,
          arguments: { questions: request.questions },
          content: [{ type: 'text', text: JSON.stringify({ pending: true, callId }) }],
        });
        void ctx.userQuestions.askTimed(request, callId, 45_000).then(result => {
          if (result.answers) {
            agent.session.append('user/message', createUserMessage({
              source: { kind: 'user-question-reply', callId, outcome: 'answered' },
              content: [{ type: 'text', text: JSON.stringify({ answers: result.answers }) }],
            }), { surfaceOp: 'append' });
          }
          complete(result.answers);
        }).catch(() => complete());
      } else {
        void ctx.userQuestions.ask(request).then(result => complete(result.answers), () => complete());
      }
    }
    return state.apply(this, args);
  };
  writeFileSync(marker + '.ready', '', { mode: 0o600 });
  return async () => {
    stop.abort();
    dispose();
    controller.state = state;
    if (controller.projections === managedProjection) controller.projections = projections;
    ctx.userQuestions.attachWait = attachWait;
    ctx.userQuestions.answer = answer;
    for (const entry of managedRoots.values()) await entry.handle.dispose();
    for (const handle of retainedAgents.reverse()) await handle.dispose();
  };
}
