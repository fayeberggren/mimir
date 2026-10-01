import { callMcpTool } from '../core/http.js';

export function isApprovalSchema(schema) {
	return schema?.type === 'object' && Object.keys(schema.properties || {}).length === 1 && schema.properties.approved?.type === 'boolean';
}

function enumOptions(schema) {
	if (Array.isArray(schema.enum) && schema.enum.every((value) => typeof value === 'string')) return schema.enum.map((value) => ({ value, title: value }));
	const choices = schema.oneOf || schema.anyOf;
	if (Array.isArray(choices) && choices.every((choice) => typeof choice?.const === 'string')) return choices.map((choice) => ({ value: choice.const, title: choice.title || choice.const }));
	return null;
}

export function buildElicitationForm(schema) {
	if (schema?.type !== 'object' || !schema.properties || typeof schema.properties !== 'object' || Array.isArray(schema.properties)) throw new Error('This information request has an unsupported form schema.');
	const form = document.createElement('form');
	form.className = 'mcp-elicitation-form';
	const readers = [];
	const required = new Set(schema.required || []);
	for (const [key, property] of Object.entries(schema.properties)) {
		if (!property || typeof property !== 'object') throw new Error(`Unsupported form field: ${key}`);
		const label = document.createElement(property.type === 'array' ? 'div' : 'label');
		label.className = 'mcp-elicitation-field';
		const title = document.createElement('span');
		title.textContent = property.title || key;
		label.appendChild(title);
		const description = property.description ? document.createElement('span') : null;
		if (description) {
			description.className = 'mcp-elicitation-description';
			description.textContent = property.description;
			label.appendChild(description);
		}
		const options = enumOptions(property);
		let input;
		let read;
		if (property.type === 'array') {
			const choices = enumOptions(property.items || {});
			if (!choices) throw new Error(`Unsupported form field: ${key}`);
			const group = document.createElement('fieldset');
			const legend = document.createElement('legend');
			legend.textContent = property.title || key;
			group.appendChild(legend);
			if (description) group.appendChild(description);
			const checkboxes = [];
			for (const choice of choices) {
				const option = document.createElement('label');
				option.className = 'mcp-elicitation-choice';
				const checkbox = document.createElement('input');
				checkbox.type = 'checkbox';
				checkbox.checked = Array.isArray(property.default) && property.default.includes(choice.value);
				option.append(checkbox, document.createTextNode(choice.title));
				group.appendChild(option);
				checkboxes.push({ checkbox, value: choice.value });
			}
			read = () => {
				const values = checkboxes.filter(({ checkbox }) => checkbox.checked).map(({ value }) => value);
				const minimum = property.minItems ?? 0;
				if (values.length < minimum || values.length > (property.maxItems ?? Infinity)) throw new Error(`${property.title || key}: choose ${minimum} to ${property.maxItems ?? choices.length} options.`);
				return values;
			};
			label.replaceChildren(group);
		} else if (options) {
			input = document.createElement('select');
			input.className = 'text-input';
			if (!required.has(key)) {
				const empty = document.createElement('option');
				empty.value = '__mcp_unselected__';
				empty.textContent = 'Choose an option';
				input.appendChild(empty);
			}
			for (const choice of options) {
				const option = document.createElement('option');
				option.value = String(options.indexOf(choice));
				option.textContent = choice.title;
				input.appendChild(option);
			}
			input.required = required.has(key);
			input.value = property.default !== undefined ? String(options.findIndex((choice) => choice.value === property.default)) : required.has(key) ? '0' : '__mcp_unselected__';
			read = () => options[Number(input.value)]?.value;
		} else if (['string', 'number', 'integer', 'boolean'].includes(property.type)) {
			input = document.createElement('input');
			input.className = 'text-input';
			input.type = property.type === 'boolean' ? 'checkbox' : (property.type === 'number' || property.type === 'integer') ? 'number' : ({ email: 'email', uri: 'url', date: 'date' }[property.format] || 'text');
			if (property.type === 'boolean') {
				input.checked = property.default === true;
				label.classList.add('mcp-elicitation-choice');
				read = () => input.checked;
			} else {
				input.required = required.has(key) && property.type !== 'string';
				if (property.default !== undefined) input.value = String(property.default);
				if (property.type === 'string') {
					if (property.minLength !== undefined) input.minLength = property.minLength;
					if (property.maxLength !== undefined) input.maxLength = property.maxLength;
					read = () => {
						if (input.value && property.format === 'date-time' && !Number.isFinite(Date.parse(input.value))) throw new Error(`${property.title || key}: enter a valid date and time.`);
						if ((input.value || required.has(key)) && input.value.length < (property.minLength ?? 0)) throw new Error(`${property.title || key}: enter at least ${property.minLength} characters.`);
						return input.value || (required.has(key) ? '' : undefined);
					};
				} else {
					input.step = property.type === 'integer' ? '1' : 'any';
					if (property.minimum !== undefined) input.min = property.minimum;
					if (property.maximum !== undefined) input.max = property.maximum;
					read = () => input.value === '' ? undefined : Number(input.value);
				}
			}
		} else throw new Error(`Unsupported form field: ${key}`);
		if (input) label.appendChild(input);
		form.appendChild(label);
		readers.push({ key, read });
	}
	return {
		form,
		read() {
			if (!form.reportValidity()) throw new Error('Complete the requested fields.');
			const content = {};
			for (const { key, read } of readers) {
				const value = read();
				if (value !== undefined) Object.defineProperty(content, key, { value, enumerable: true, configurable: true });
			}
			return content;
		},
	};
}

export function requestMcpInput(params, server, { signal } = {}) {
	if (signal?.aborted) return Promise.resolve({ action: 'cancel' });
	return new Promise((resolve) => {
		const previousFocus = document.activeElement;
		const overlay = document.createElement('div');
		overlay.className = 'modal-overlay';
		const dialog = document.createElement('div');
		dialog.className = 'modal-dialog';
		dialog.setAttribute('role', 'dialog');
		dialog.setAttribute('aria-modal', 'true');
		const title = document.createElement('h3');
		title.className = 'modal-title';
		title.id = `mcp-elicitation-${globalThis.crypto?.randomUUID?.() || `${Date.now()}-${Math.random().toString(36).slice(2)}`}`;
		title.textContent = `Information requested by ${server}`;
		dialog.setAttribute('aria-labelledby', title.id);
		const message = document.createElement('p');
		message.className = 'modal-message';
		message.textContent = params.message || 'This tool needs your response before continuing.';
		const status = document.createElement('p');
		status.className = 'mcp-elicitation-status';
		status.setAttribute('role', 'status');
		const approval = isApprovalSchema(params.requestedSchema);
		let fields;
		try {
			if (![undefined, 'form'].includes(params.mode)) throw new Error('This MCP information request uses an unsupported mode.');
			if (!approval) fields = buildElicitationForm(params.requestedSchema);
		} catch (error) { status.textContent = error.message; }
		const actions = document.createElement('div');
		actions.className = 'modal-actions';
		let settled = false;
		const close = (response) => {
			if (settled) return;
			settled = true;
			signal?.removeEventListener('abort', abort);
			overlay.remove();
			if (document.contains(previousFocus)) previousFocus.focus?.();
			resolve(response);
		};
		const abort = () => close({ action: 'cancel' });
		const button = (label, action, className = 'btn') => {
			const element = document.createElement('button');
			element.type = 'button';
			element.className = className;
			element.textContent = label;
			element.addEventListener('click', action);
			actions.appendChild(element);
			return element;
		};
		const cancel = button('Cancel', abort);
		button('Decline', () => close({ action: 'decline' }));
		const accept = button(approval ? 'Approve' : 'Submit', () => {
			try { close({ action: 'accept', content: approval ? { approved: true } : fields.read() }); }
			catch (error) { status.textContent = error.message; }
		}, 'btn btn-primary');
		accept.disabled = Boolean(status.textContent);
		fields?.form.addEventListener('submit', (event) => { event.preventDefault(); accept.click(); });
		dialog.append(title, message);
		if (fields) dialog.appendChild(fields.form);
		dialog.append(status, actions);
		overlay.appendChild(dialog);
		overlay.addEventListener('click', (event) => { if (event.target === overlay) abort(); });
		dialog.addEventListener('keydown', (event) => {
			if (event.key === 'Escape') { event.preventDefault(); abort(); }
			if (event.key === 'Tab') {
				const controls = [...dialog.querySelectorAll('button:not(:disabled), input:not(:disabled), select:not(:disabled)')];
				const first = controls[0], last = controls.at(-1);
				if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last?.focus(); }
				else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first?.focus(); }
			}
		});
		signal?.addEventListener('abort', abort, { once: true });
		document.body.appendChild(overlay);
		requestAnimationFrame(() => { if (!settled) { overlay.classList.add('visible'); cancel.focus(); } });
	});
}

export async function completeMcpCall(params, requestInput, options = {}) {
	let request = { ...params };
	for (let round = 0; round < 16; round++) {
		const result = await callMcpTool(request, options);
		if (result?.resultType !== 'input_required') {
			if (result?.resultType !== 'complete' || !Array.isArray(result.content)) throw new Error('MCP tool returned an invalid result.');
			if (result?.isError) throw new Error((result.content || []).filter((item) => item.type === 'text').map((item) => item.text).join('\n') || 'MCP tool failed.');
			return result;
		}
		const inputs = Object.entries(result.inputRequests || {});
		if (!inputs.length) throw new Error('MCP tool requires input but did not provide an information request.');
		const inputResponses = {};
		for (const [id, input] of inputs) {
			if (input.method !== 'elicitation/create' || ![undefined, 'form'].includes(input.params?.mode)) throw new Error('This MCP information request uses an unsupported mode.');
			Object.defineProperty(inputResponses, id, { value: await requestInput(input.params, params.server), enumerable: true });
		}
		request = { ...params, inputResponses, requestState: result.requestState };
	}
	throw new Error('MCP tool exceeded the information-request limit.');
}
