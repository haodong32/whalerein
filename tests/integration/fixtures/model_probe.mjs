// Exercise the source's catalog and persistence boundaries in a disposable profile.
import { appendFileSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-model-probe';
export const inject = ['llm', 'agentDefaultModel'];

export function apply(ctx) {
  const mode = process.env.WHALEREIN_FIXTURE_MODEL_PROBE;
  const facts = process.env.WHALEREIN_FIXTURE_MODEL_FACTS;
  const record = value => appendFileSync(facts, JSON.stringify(value) + '\n');
  if (mode === 'provider-failure') {
    const llm = ctx.llm;
    const providers = llm.listProviders;
    const models = llm.listModels;
    llm.listProviders = function (...args) {
      return [...providers.apply(this, args), { id: 'fixture-bad-provider', name: 'Fixture failure' }];
    };
    llm.listModels = function (provider, ...args) {
      if (provider === 'fixture-bad-provider') {
        throw new Error('fixture-provider-private-diagnostic');
      }
      return models.call(this, provider, ...args);
    };
    writeFileSync(facts, '', { mode: 0o600 });
    return () => {
      llm.listProviders = providers;
      llm.listModels = models;
    };
  }

  const defaults = ctx.agentDefaultModel;
  const save = defaults.saveSelection;
  defaults.saveSelection = async function (...args) {
    record({ event: 'save-attempt' });
    if (mode === 'save-failure') throw new Error('Fixture model default persistence failed');
    const result = await save.apply(this, args);
    const { provider, model } = defaults.currentSelection();
    record({ event: 'save-complete', provider, model });
    return result;
  };
  writeFileSync(facts, '', { mode: 0o600 });
  return () => { defaults.saveSelection = save; };
}
