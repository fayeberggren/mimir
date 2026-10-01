import assert from 'node:assert/strict';
import { mountAiSection } from '../../frontend/js/pages/settings/ai-section.js';
import { mountLlamacppSection } from '../../frontend/js/pages/settings/llamacpp-section.js';

const numericInputs = new Map([
	['#temperature-input', { value: '0' }],
	['#temperature-slider', { value: '0' }],
	['#llamacpp-top-p', { value: '0' }],
	['#llamacpp-min-p', { value: '0' }],
	['#llamacpp-repeat-penalty', { value: '0' }],
]);
const numericRoot = { querySelector: (selector) => numericInputs.get(selector) || null };
const aiSection = mountAiSection(numericRoot);
aiSection.populate({ temperature: 0 });
assert.equal(numericInputs.get('#temperature-input').value, 0);
assert.equal(aiSection.read().temperature, 0, 'zero temperature must remain deterministic');
const llamaSection = mountLlamacppSection(numericRoot);
const sampling = llamaSection.read();
assert.equal(sampling.llamacppTopP, 0);
assert.equal(sampling.llamacppMinP, 0, 'zero min-p must disable the filter');
assert.equal(sampling.llamacppRepeatPenalty, 0);
