import assert from 'node:assert/strict';
import { loadFragment } from '../../frontend/js/core/fragment-loader.js';

const originalFetch = globalThis.fetch;
const originalDocument = globalThis.document;
try {
	let outlet;
	const replaced = [];
	const makeFragment = (name) => ({
		name, classList: { add() {} }, matches() { return true; },
		replaceWith(fragment) { replaced.push(fragment.name); outlet = fragment; },
	});
	outlet = makeFragment('original');
	globalThis.document = {
		querySelector() { return outlet; },
		createElement() { return {
			set innerHTML(name) { this.content = { querySelector: () => makeFragment(name) }; },
		}; },
	};
	globalThis.fetch = async (url) => new Response(String(url));
	let finishPreparation;
	let preparationStarted;
	const started = new Promise((resolve) => { preparationStarted = resolve; });
	const preparing = new Promise((resolve) => { finishPreparation = resolve; });
	const staleNavigation = loadFragment('pages/first.html', { prepareFragment() { preparationStarted(); return preparing; } });
	await started;
	await loadFragment('pages/second.html');
	finishPreparation();
	assert.equal(await staleNavigation, null, 'an aborted prepared fragment must not replace the newer route');
	assert.deepEqual(replaced, ['pages/second.html']);

} finally {
	globalThis.fetch = originalFetch;
	if (originalDocument === undefined) delete globalThis.document;
	else globalThis.document = originalDocument;
}
