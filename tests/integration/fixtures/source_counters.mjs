// Observe the native boundary without recording session IDs or request arguments.
import { appendFileSync, existsSync, readFileSync, unlinkSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';

export const name = 'whalerein-source-counters';
export const inject = ['sessionController'];

export function apply(ctx) {
  const file = process.env.WHALEREIN_FIXTURE_SOURCE_COUNTERS;
  if (!file) throw new Error('Source counter path is required');
  ctx.effect(() => {
    const controller = ctx.sessionController;
    const create = controller.create;
    const fork = controller.fork;
    const cancel = controller.cancel;
    const select = controller.selectModel;
    const list = controller.list;
    const events = controller.events;
    const state = controller.state;
    const prompt = controller.prompt;
    const updateQueue = controller.updateQueue;
    const failList = file + ".fail-list";
    const holdHistory = file + ".hold-history";
    const queueFault = file + '.queue-fault';
    let refreshFault;
    let preflightPaused = false;
    appendFileSync(file, '', { mode: 0o600 });
    const observedCreate = async function (...args) {
      appendFileSync(file, 'create\n');
      const gate = file + '.hold-create';
      if (existsSync(gate)) {
        appendFileSync(file, 'create-held\n');
        const deadline = Date.now() + 25_000;
        while (existsSync(gate)) {
          if (Date.now() >= deadline) throw new Error('Fixture create timed out');
          await delay(20);
        }
      }
      return create.apply(this, args);
    };
    const observedList = function (...args) {
      if (existsSync(failList)) {
        unlinkSync(failList);
        throw new Error('Fixture inventory read failed');
      }
      return list.apply(this, args);
    };
    const observedEvents = async function (query, signal) {
      if (existsSync(file + '.fail-history')) {
        appendFileSync(file, 'history-read-failed\n');
        throw new Error('Fixture history read failed');
      }
      const page = await events.call(this, query, signal);
      if (query?.throughSeq === undefined || query.beforeSeq !== undefined || !existsSync(holdHistory)) {
        return page;
      }
      // Hold an already sampled opening page so live work starts while its
      // client is still waiting for the anchored history baseline.
      appendFileSync(file, 'history-held\n');
      const deadline = Date.now() + 15_000;
      try {
        while (existsSync(holdHistory)) {
          if (Date.now() >= deadline) throw new Error('Fixture history gate timed out');
          await delay(20, undefined, { signal });
        }
      } finally {
        if (signal?.aborted) appendFileSync(file, 'history-aborted\n');
      }
      return page;
    };
    async function holdNativeCall(name) {
      const gate = file + '.hold-' + name;
      if (!existsSync(gate)) return;
      appendFileSync(file, name + '-held\n');
      const deadline = Date.now() + 20_000;
      while (existsSync(gate)) {
        if (Date.now() >= deadline) throw new Error('Fixture native operation gate timed out');
        await delay(20);
      }
    }
    const observedFork = async function (...args) {
      appendFileSync(file, 'fork\n');
      await holdNativeCall('fork');
      return fork.apply(this, args);
    };
    const observedCancel = async function (...args) {
      appendFileSync(file, 'cancel\n');
      const gate = file + '.hold-cancel';
      if (existsSync(gate)) {
        appendFileSync(file, 'cancel-held\n');
        const deadline = Date.now() + 15_000;
        while (existsSync(gate)) {
          if (Date.now() >= deadline) throw new Error('Fixture cancel timed out');
          await delay(20);
        }
      }
      return cancel.apply(this, args);
    };
    const observedSelect = async function (...args) {
      appendFileSync(file, 'select-model\n');
      await holdNativeCall('select-model');
      return select.apply(this, args);
    };
    controller.create = observedCreate;
    if (typeof fork === 'function') controller.fork = observedFork;
    if (typeof cancel === 'function') controller.cancel = observedCancel;
    if (typeof select === 'function') controller.selectModel = observedSelect;
    controller.list = observedList;
    controller.events = observedEvents;
    const observedState = async function (...args) {
      appendFileSync(file, 'read-state\n');
      if (refreshFault && args[0]?.sessionId === refreshFault.sessionId && --refreshFault.reads === 0) {
        refreshFault = undefined;
        appendFileSync(file, 'queue-refresh-failed\n');
        throw new Error('Fixture queue refresh failed');
      }
      const value = await state.apply(this, args);
      const preflight = file + '.hold-queue-preflight';
      if (!preflightPaused && existsSync(preflight)) {
        preflightPaused = true;
        appendFileSync(file, 'queue-preflight-held\n');
        try {
          const deadline = Date.now() + 25_000;
          while (existsSync(preflight)) {
            if (Date.now() >= deadline) throw new Error('Fixture queue preflight timed out');
            await delay(20, undefined, { signal: args[1] });
          }
        } finally {
          preflightPaused = false;
        }
      }
      const idleSample = file + '.hold-idle-sample';
      if (value.running === false && existsSync(idleSample)) {
        // The delivery adapter already sampled idle. Let a native prompt
        // start while that sample is in flight and before its send.
        appendFileSync(file, 'idle-sample-held\n');
        const deadline = Date.now() + 15_000;
        while (existsSync(idleSample)) {
          if (Date.now() >= deadline) throw new Error('Fixture idle sample gate timed out');
          await delay(20, undefined, { signal: args[1] });
        }
      }
      const futureContent = file + '.queue-unknown-block';
      if (value.queue?.length && existsSync(futureContent)) {
        const marker = readFileSync(futureContent, 'utf8');
        const [item, ...rest] = value.queue;
        const block = { type: 'unknown-future', details: { nested: { arguments: { value: marker } } } };
        return { ...value, queue: [{ ...item, content: [...item.content, block] }, ...rest] };
      }
      return existsSync(file + '.queue-idle') ? { ...value, running: false } : value;
    };
    const observedUpdate = async function (...args) {
      appendFileSync(file, 'update-queue\n');
      const queueGate = file + '.hold-queue-update';
      const promotionGate = file + '.hold-promotion';
      const holdUpdate = existsSync(queueGate);
      const gate = holdUpdate ? queueGate : promotionGate;
      if (holdUpdate || (args[0]?.action?.kind === 'steer' && existsSync(promotionGate))) {
        appendFileSync(file, holdUpdate ? 'queue-update-held\n' : 'promotion-held\n');
        const deadline = Date.now() + 15_000;
        while (existsSync(gate)) {
          if (Date.now() >= deadline) throw new Error('Fixture promotion gate timed out');
          await delay(20);
        }
      }
      const resultGate = file + '.hold-queue-result';
      if (existsSync(resultGate)) {
        const result = await updateQueue.apply(this, args);
        if (result?.accepted !== true) throw new Error('Fixture expected a native queue removal');
        appendFileSync(file, 'queue-result-held\n');
        const deadline = Date.now() + 25_000;
        while (existsSync(resultGate)) {
          if (Date.now() >= deadline) throw new Error('Fixture queue result timed out');
          await delay(20);
        }
        return result;
      }
      if (!existsSync(queueFault)) return updateQueue.apply(this, args);
      const kind = readFileSync(queueFault, 'utf8');
      unlinkSync(queueFault);
      const receipt = await updateQueue.apply(this, args);
      if (receipt?.accepted !== true) throw new Error('Fixture expected a native queue mutation');
      if (kind === 'receipt') throw new Error('Fixture lost the queue acknowledgement');
      if (kind !== 'refresh') throw new Error('Unknown fixture queue fault');
      // The App Server reads state to complete the mutation response first.
      // The CLI then issues its own inventory refresh as a separate RPC.
      refreshFault = { sessionId: args[0].sessionId, reads: 2 };
      return receipt;
    };
    if (typeof state === 'function') controller.state = observedState;
    const observedPrompt = async function (...args) {
      appendFileSync(file, 'prompt\n');
      const marker = file + '.unconfirmed-prompt';
      const kind = existsSync(marker) ? readFileSync(marker, 'utf8') : undefined;
      if (kind !== undefined) unlinkSync(marker);
      const gate = file + '.hold-prompt';
      if (existsSync(gate)) {
        appendFileSync(file, 'prompt-held\n');
        const deadline = Date.now() + 15_000;
        while (existsSync(gate)) {
          if (Date.now() >= deadline) throw new Error('Fixture prompt gate timed out');
          await delay(20, undefined, { signal: args[1] });
        }
      }
      if (kind === undefined) return prompt.apply(this, args);
      // Corrupt only the return value, after the real prompt has entered DSH.
      const receipt = await prompt.apply(this, args);
      if (receipt?.accepted !== true) throw new Error('Fixture expected native prompt admission');
      appendFileSync(file, 'prompt-admitted\n');
      switch (kind) {
        case 'missing': return undefined;
        case 'negative': return { accepted: false };
        case 'empty': return {};
        case 'lost': throw new Error('Fixture lost the prompt acknowledgement');
        default: throw new Error('Invalid fixture prompt receipt fault');
      }
    };
    if (typeof prompt === 'function') controller.prompt = observedPrompt;
    if (typeof updateQueue === 'function') controller.updateQueue = observedUpdate;
    return () => {
      if (controller.create === observedCreate) controller.create = create;
      if (controller.fork === observedFork) controller.fork = fork;
      if (controller.cancel === observedCancel) controller.cancel = cancel;
      if (controller.selectModel === observedSelect) controller.selectModel = select;
      if (controller.list === observedList) controller.list = list;
      if (controller.events === observedEvents) controller.events = events;
      if (controller.state === observedState) controller.state = state;
      if (controller.prompt === observedPrompt) controller.prompt = prompt;
      if (controller.updateQueue === observedUpdate) controller.updateQueue = updateQueue;
    };
  });
}
