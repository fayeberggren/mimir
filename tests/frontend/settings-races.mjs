import assert from 'node:assert/strict';
import * as Settings from '../../frontend/js/services/settings.js';

const originalFetch = globalThis.fetch;
const originalSetInterval = globalThis.setInterval;
const originalClearInterval = globalThis.clearInterval;
try {
	let backend = { temperature: 1, systemPrompt: 'old' };
	let delayedPoll = null;
	globalThis.fetch = async (_url, options = {}) => {
		if (options.method === 'PUT') {
			backend = { ...backend, ...JSON.parse(options.body) };
			return Response.json(backend);
		}
		if (delayedPoll) return delayedPoll;
		return Response.json(backend);
	};
	await Settings.init();
	await Promise.all([Settings.save({ temperature: 0 }), Settings.save({ systemPrompt: 'new' })]);
	assert.equal(Settings.get().temperature, 0, 'concurrent settings saves must retain both patches');
	assert.equal(Settings.get().systemPrompt, 'new');

	let poll;
	globalThis.setInterval = (callback) => { poll = callback; return 1; };
	globalThis.clearInterval = () => {};
	Settings.startPolling();
	let resolvePoll;
	delayedPoll = new Promise((resolve) => { resolvePoll = resolve; });
	const polling = poll();
	await Settings.save({ temperature: 0.25 });
	resolvePoll(Response.json({ temperature: 0, systemPrompt: 'new' }));
	await polling;
	assert.equal(Settings.get().temperature, 0.25, 'a poll started before a save must not roll settings back');
	Settings.stopPolling();

} finally {
	Settings.stopPolling();
	globalThis.fetch = originalFetch;
	globalThis.setInterval = originalSetInterval;
	globalThis.clearInterval = originalClearInterval;
}
