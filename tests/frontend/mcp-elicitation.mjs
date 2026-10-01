import assert from 'node:assert/strict';
import { buildElicitationForm, completeMcpCall, isApprovalSchema } from '../../frontend/js/services/mcp-elicitation.js';

class Element {
	constructor(tag) { this.tagName = tag; this.children = []; this.value = ''; this.checked = false; }
	append(...children) { this.children.push(...children); }
	appendChild(child) { this.children.push(child); return child; }
	replaceChildren(...children) { this.children = children; }
	classList = { add() {} };
	reportValidity() { return true; }
}
const originalDocument = globalThis.document;
const originalFetch = globalThis.fetch;
globalThis.document = { createElement: (tag) => new Element(tag), createTextNode: (text) => ({ textContent: text }) };
try {
	const { form, read } = buildElicitationForm({ type: 'object', properties: {
		name: { type: 'string', default: 'Ada' }, count: { type: 'number', default: 0 },
		confirmed: { type: 'boolean', default: false }, color: { type: 'string', oneOf: [{ const: 'red', title: 'Red' }, { const: 'blue', title: 'Blue' }], default: 'blue' },
		areas: { type: 'array', items: { type: 'string', enum: ['web', 'primary'] }, default: ['primary'], minItems: 1, maxItems: 1 },
		optional: { type: 'integer' },
	} });
	assert.deepEqual(read(), { name: 'Ada', count: 0, confirmed: false, color: 'blue', areas: ['primary'] });
	form.children[0].children.at(-1).value = 'Grace';
	form.children[1].children.at(-1).value = '1.25';
	form.children[2].children.at(-1).checked = true;
	assert.equal(read().name, 'Grace');
	assert.equal(read().count, 1.25);
	assert.equal(read().confirmed, true);
	const group = form.children[4].children[0];
	group.children[1].children[0].checked = true;
	assert.throws(read, /choose 1 to 1/);
	assert.throws(() => buildElicitationForm({ type: 'object', properties: { nested: { type: 'object' } } }), /Unsupported form field/);
	assert.equal(isApprovalSchema({ type: 'object', properties: { approved: { type: 'boolean' } } }), true);
	assert.equal(isApprovalSchema({ type: 'object', properties: { approved: { type: 'string' } } }), false);
	assert.deepEqual(buildElicitationForm({ type: 'object', required: ['text', 'choices'], properties: {
		text: { type: 'string' }, choices: { type: 'array', items: { type: 'string', enum: ['one'] } },
		empty: { type: 'string', enum: ['', 'other'], default: '' }, optional: { type: 'string', minLength: 2 },
	} }).read(), { text: '', choices: [], empty: '' });
	assert.throws(buildElicitationForm({ type: 'object', required: ['text'], properties: { text: { type: 'string', minLength: 1 } } }).read, /at least 1/);
	const describedArray = buildElicitationForm({ type: 'object', properties: { choices: { type: 'array', description: 'Select the sections to include.', items: { type: 'string', enum: ['one'] } } } });
	assert.equal(describedArray.form.children[0].tagName, 'div', 'array groups do not nest labels');
	assert.equal(describedArray.form.children[0].children[0].children[1].textContent, 'Select the sections to include.');

	const calls = [];
	const argumentsObject = { checkpoint_id: 'checkpoint', path: 'file.txt' };
	globalThis.fetch = async (url, options) => {
		assert.equal(url, '/api/mcp/call');
		calls.push(JSON.parse(options.body));
		return Response.json(calls.length === 1 ? { resultType: 'input_required', requestState: 'opaque-state', inputRequests: {
			constructor: { method: 'elicitation/create', params: { message: 'Approve rollback?', requestedSchema: { type: 'object', properties: { approved: { type: 'boolean' } } } } },
		} } : { resultType: 'complete', content: [{ type: 'text', text: 'Rolled back.' }], isError: false });
	};
	await completeMcpCall({ server: 'builtin', name: 'rollback_file_edit', arguments: argumentsObject }, async (params, server) => {
		assert.equal(server, 'builtin'); assert.equal(params.message, 'Approve rollback?');
		return { action: 'accept', content: { approved: true } };
	});
	assert.equal(calls.length, 2);
	assert.deepEqual(calls[1], { server: 'builtin', name: 'rollback_file_edit', arguments: argumentsObject, requestState: 'opaque-state', inputResponses: { constructor: { action: 'accept', content: { approved: true } } } });
	globalThis.fetch = async () => Response.json({ resultType: 'input_required', inputRequests: { request: { method: 'elicitation/create', params: { mode: 'url', url: 'https://example.org' } } } });
	await assert.rejects(completeMcpCall({ server: 'remote', name: 'tool', arguments: {} }, () => assert.fail('unsupported URL mode must not be accepted')), /unsupported mode/);
	globalThis.fetch = async () => Response.json({ resultType: 'complete', isError: true, content: [{ type: 'text', text: 'Declined.' }] });
	await assert.rejects(completeMcpCall({ server: 'builtin', name: 'rollback_file_edit', arguments: {} }, () => {}), /Declined/);
	globalThis.fetch = async () => Response.json({ resultType: 'unexpected' });
	await assert.rejects(completeMcpCall({ server: 'builtin', name: 'tool', arguments: {} }, () => {}), /invalid result/);
} finally { globalThis.document = originalDocument; globalThis.fetch = originalFetch; }
