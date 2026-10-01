import assert from 'node:assert/strict';
import { mountModelManager } from '../../frontend/js/pages/settings/model-manager-section.js';

class Element {
	constructor() {
		this.children = [];
		this.handlers = new Map();
		this.value = '';
		this.textContent = '';
		this.dataset = {};
		this._innerHTML = '';
	}
	set innerHTML(value) { this._innerHTML = value; this.children = []; }
	get innerHTML() { return this._innerHTML; }
	appendChild(child) { child.parentElement = this; this.children.push(child); return child; }
	append(...children) { children.forEach((child) => this.appendChild(child)); }
	addEventListener(name, handler) { this.handlers.set(name, handler); }
	removeEventListener(name) { this.handlers.delete(name); }
	closest() { return this; }
	click() { return this.handlers.get('click')?.({ target: this }); }
}

const selectors = ['#hf-search-input', '#hf-search-btn', '#hf-search-status', '#hf-results-list', '#hf-sort-select', '#hf-filter-image', '#hf-filter-audio', '#hf-local-models-list'];
const elements = new Map(selectors.map((selector) => [selector, new Element()]));
const timers = new Map();
const originalFetch = globalThis.fetch;
const originalDocument = globalThis.document;
const originalInterval = globalThis.setInterval;
const originalClear = globalThis.clearInterval;
let dispose;
const flush = () => new Promise((resolve) => setImmediate(resolve));
try {
	globalThis.document = { createElement: () => new Element() };
	globalThis.setInterval = (callback) => { const id = Symbol(); timers.set(id, callback); return id; };
	globalThis.clearInterval = (id) => timers.delete(id);
	const searches = [];
	let downloadStatus = 'cancelled';
	let pendingStatus;
	globalThis.fetch = async (url) => {
		if (url.startsWith('/api/huggingface/search')) return new Promise((resolve) => searches.push(resolve));
		if (url.startsWith('/api/huggingface/files')) return Response.json({ gguf: [{ path: 'model-Q4_K_M.gguf', name: 'model-Q4_K_M.gguf' }] });
		if (url === '/api/huggingface/download') return Response.json({ status: 'started', job_id: 'job' });
		if (url.startsWith('/api/huggingface/download-status')) {
			if (downloadStatus === 'pending') return new Promise((resolve) => { pendingStatus = resolve; });
			return Response.json({ status: downloadStatus });
		}
		return Response.json({ data: [] });
	};
	dispose = mountModelManager({ querySelector: (selector) => elements.get(selector) });
	const input = elements.get('#hf-search-input');
	input.value = 'first';
	const first = elements.get('#hf-search-btn').click();
	input.value = 'second';
	const second = elements.get('#hf-search-btn').click();
	searches[1](Response.json({ total: 2, data: [{ id: 'org/new', name: 'New result' }] }));
	await second;
	searches[0](Response.json({ total: 1, data: [{ id: 'org/old', name: 'Stale result' }] }));
	await first;
	assert.match(elements.get('#hf-search-status').innerHTML, /Found 2/);
	assert.match(elements.get('#hf-results-list').children[0].innerHTML, /New result/);

	const area = new Element();
	const button = new Element();
	button.dataset.hfDownload = 'org/model';
	button.parentElement = area;
	elements.get('#hf-results-list').handlers.get('click')({ target: button });
	await flush();
	const picker = area.children[0];
	picker.children[0].value = 'model-Q4_K_M.gguf';
	picker.children[1].click();
	await flush();
	assert.equal(timers.size, 1);
	[...timers.values()][0]();
	await flush();
	assert.equal(timers.size, 0, 'cancelled downloads must stop polling');
	assert.match(elements.get('#hf-search-status').innerHTML, /Download cancelled/);

	button.parentElement = area;
	elements.get('#hf-results-list').handlers.get('click')({ target: button });
	await flush();
	area.children[0].children[0].value = 'model-Q4_K_M.gguf';
	area.children[0].children[1].click();
	await flush();
	downloadStatus = 'pending';
	[...timers.values()][0]();
	await flush();
	const previousStatus = elements.get('#hf-search-status').innerHTML;
	dispose();
	assert.equal(timers.size, 0, 'leaving settings must dispose download timers');
	pendingStatus(Response.json({ status: 'completed', directory_name: 'org/model' }));
	await flush();
	assert.equal(elements.get('#hf-search-status').innerHTML, previousStatus, 'an old request must not update a disposed page');
} finally {
	dispose?.();
	globalThis.fetch = originalFetch;
	globalThis.setInterval = originalInterval;
	globalThis.clearInterval = originalClear;
	if (originalDocument === undefined) delete globalThis.document;
	else globalThis.document = originalDocument;
}
