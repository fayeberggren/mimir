import assert from 'node:assert/strict';
import { buildToolCallElement } from '../../frontend/js/pages/chat/thread-view.js';

class Element {
	constructor() { this.children = []; }
	append(...children) { this.children.push(...children); }
	appendChild(child) { this.children.push(child); return child; }
	setAttribute() {}
}
const previousDocument = globalThis.document;
globalThis.document = { createElement: () => new Element() };
try {
	const mcpResult = { resultType: 'complete', structuredContent: null, content: [
		{ type: 'text', text: 'A visible result' },
		{ type: 'resource_link', uri: 'file:///report.txt', name: 'Report' },
	] };
	const card = buildToolCallElement({ serverId: 'remote', toolName: 'tool', status: 'completed', output: null, mcpResult });
	assert.equal(card.children[1].children[1].textContent, JSON.stringify(mcpResult, null, 2));
	for (const output of [false, 0, ['result']]) {
		const legacy = buildToolCallElement({ name: 'legacy', output });
		assert.equal(legacy.children[1].children[1].textContent, typeof output === 'object' ? JSON.stringify(output, null, 2) : String(output));
	}
} finally { globalThis.document = previousDocument; }
