// Exercise the source's catalog and persistence boundaries in a disposable profile.
import { appendFileSync, existsSync, writeFileSync } from 'node:fs';

export const name = 'whalerein-model-probe';
export const inject = ['llm', 'agentDefaultModel', 'sessionController'];

export function apply(ctx) {
  const mode = process.env.WHALEREIN_FIXTURE_MODEL_PROBE;
  const facts = process.env.WHALEREIN_FIXTURE_MODEL_FACTS;
  const record = value => appendFileSync(facts, JSON.stringify(value) + '\n');
  if (mode === 'questions-unavailable') {
    const controller = ctx.sessionController;
    const projections = controller.projections;
    if (!existsSync(facts + '.enable-projections')) controller.projections = undefined;
    writeFileSync(facts, '', { mode: 0o600 });
    return () => { controller.projections = projections; };
  }
  if (mode === 'catalog-only' || (mode === 'reload-catalog-only' && existsSync(facts + '.catalog-only'))) {
    const controller = ctx.sessionController;
    const projections = controller.projections;
    const select = controller.selectModel;
    controller.projections = undefined;
    controller.selectModel = undefined;
    writeFileSync(facts, '', { mode: 0o600 });
    return () => {
      controller.projections = projections;
      controller.selectModel = select;
    };
  }
  if (mode === 'reload-catalog-only') {
    writeFileSync(facts, '', { mode: 0o600 });
    return;
  }
  if (mode === 'counts') {
    const controller = ctx.sessionController;
    const projections = controller.projections;
    const select = controller.selectModel;
    const catalog = controller.modelCatalog;
    controller.projections = function (...args) {
      record({ event: 'read-model' });
      return projections.apply(this, args);
    };
    controller.selectModel = function (...args) {
      record({ event: 'select-model' });
      return select.apply(this, args);
    };
    controller.modelCatalog = function (...args) {
      record({ event: 'catalog' });
      return catalog.apply(this, args);
    };
    writeFileSync(facts, '', { mode: 0o600 });
    return () => {
      controller.projections = projections;
      controller.selectModel = select;
      controller.modelCatalog = catalog;
    };
  }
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
