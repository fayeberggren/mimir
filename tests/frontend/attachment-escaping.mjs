import assert from 'node:assert/strict';
import { buildContentContainer } from '../../frontend/js/pages/chat/thread-view.js';
import { InlineAttachmentManager } from '../../frontend/js/pages/chat/attachments.js';

class FakeElement {
	constructor(tagName) {
		this.tagName = String(tagName).toUpperCase();
		this.className = '';
		this.children = [];
		this.attributes = {};
		this.open = false;
		this._textContent = '';
		this._innerHTML = '';
		this.dataset = {};
		this.classList = { add: (name) => { this.className += ` ${name}`; } };
	}

	querySelector() { return null; }

	setAttribute(name, value) {
		this.attributes[String(name)] = String(value ?? '');
	}

	append(...nodes) {
		nodes.forEach((node) => this.appendChild(node));
	}

	appendChild(node) {
		this.children.push(node);
		return node;
	}

	set textContent(value) {
		this._textContent = String(value ?? '');
		this._innerHTML = '';
		this.children = [];
	}

	get textContent() {
		if (this.children.length > 0) {
			return this.children.map((child) => child.textContent ?? '').join('');
		}
		return this._textContent;
	}

	set innerHTML(value) {
		this._innerHTML = String(value ?? '');
		this._textContent = '';
		this.children = [];
	}

	get innerHTML() {
		return this._innerHTML;
	}
}


const originalDocument = globalThis.document;
globalThis.document = { createElement: (name) => new FakeElement(name) };
try {
	const unsafeAttachment = { id: 'file', name: 'bad<img src=x onerror=alert(1)>.x<svg onload=alert(2)>', size: 3 };
	const attachmentContainer = buildContentContainer({ role: 'user', parts: [{ type: 'attachment', ...unsafeAttachment }] }, false, null);
	assert.doesNotMatch(attachmentContainer.children[0].innerHTML, /<img src=x|<svg onload=/i);
	assert.match(attachmentContainer.children[0].innerHTML, /bad&lt;img/);
	const attachmentChip = InlineAttachmentManager.prototype.createChipElement.call({}, unsafeAttachment);
	assert.doesNotMatch(attachmentChip.innerHTML, /<img src=x|<svg onload=/i);
	const imageChip = InlineAttachmentManager.prototype.createChipElement.call({}, { ...unsafeAttachment, isImage: true, data: 'data:image/png;base64,x" onerror="alert(3)' });
	assert.doesNotMatch(imageChip.innerHTML, /src="[^"]*" onerror=/);
	assert.match(imageChip.innerHTML, /&quot; onerror=&quot;/);

} finally {
	if (originalDocument === undefined) delete globalThis.document;
	else globalThis.document = originalDocument;
}
