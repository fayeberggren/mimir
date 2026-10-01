// UI setup for chat toolbar controls: dropdowns, model selector, tools toggle, file upload.

import { getModels } from '../../core/http.js';
import { setModelMetadata, getModelContextLength, updateContextUI } from './context.js';
import {
	getChatModel,
	getCurrentChatId,
	setChatModel,
	setLastSelectedModel,
	getLastSelectedModel,
} from './repository.js';
import * as SettingsStore from '../../services/settings.js';

// ─── Dropdowns ────────────────────────────────────────────────────────────────

export function initDropdowns(root, signal) {
	root.querySelectorAll('.chat-dropdown').forEach((dropdown) => {
		const toggle = dropdown.querySelector('.chat-dropdown-toggle');
		const menu   = dropdown.querySelector('.chat-dropdown-menu');
		const isMulti = dropdown.hasAttribute('data-multi');

		toggle?.addEventListener('click', (e) => {
			e.preventDefault();
			const isOpen = dropdown.classList.contains('open');
			root.querySelectorAll('.chat-dropdown.open').forEach((d) => {
				if (d !== dropdown) {
					d.classList.remove('open');
					d.querySelector('.chat-dropdown-toggle')?.setAttribute('aria-expanded', 'false');
				}
			});
			dropdown.classList.toggle('open', !isOpen);
			toggle.setAttribute('aria-expanded', String(!isOpen));
		}, { signal });

		if (!isMulti) {
			const items = dropdown.querySelectorAll('.chat-dropdown-item');
			const label = dropdown.querySelector('.chat-dropdown-label');
			items.forEach((item) => {
				item.addEventListener('click', () => {
					items.forEach(i => { i.classList.remove('selected'); i.setAttribute('aria-selected', 'false'); });
					item.classList.add('selected');
					item.setAttribute('aria-selected', 'true');
					if (label) label.textContent = item.textContent;
					dropdown.classList.remove('open');
					toggle?.setAttribute('aria-expanded', 'false');
				}, { signal });
			});
		} else {
			menu?.addEventListener('click', (e) => e.stopPropagation(), { signal });
		}
	});

	document.addEventListener('click', (e) => {
		if (!e.target.closest('.chat-dropdown')) {
			root.querySelectorAll('.chat-dropdown.open').forEach((d) => {
				d.classList.remove('open');
				d.querySelector('.chat-dropdown-toggle')?.setAttribute('aria-expanded', 'false');
			});
		}
	}, { signal });
}

// ─── File upload ──────────────────────────────────────────────────────────────

export function initUpload(root, inputEl, attachmentManager, signal) {
	const uploadBtn   = root.querySelector('#chatUploadBtn');
	const uploadInput = root.querySelector('#chatUploadInput');
	const uploadLabel = root.querySelector('#chatUploadLabel');
	if (!uploadBtn || !uploadInput) return;

	const updateCount = () => {
		const count = attachmentManager.getAttachments().length;
		if (count > 0) uploadBtn.dataset.count = String(count);
		else delete uploadBtn.dataset.count;
		if (uploadLabel) uploadLabel.textContent = 'Upload';
	};

	uploadBtn.addEventListener('click', () => uploadInput.click(), { signal });
	uploadInput.addEventListener('change', async () => {
		const selected = Array.from(uploadInput.files || []);
		uploadInput.value = '';
		for (const file of selected) await attachmentManager.addFile(file);
		updateCount();
	}, { signal });

	attachmentManager.options.onAttachmentAdded   = updateCount;
	attachmentManager.options.onAttachmentRemoved = updateCount;
	updateCount();
}

// ─── Input auto-resize / empty state ─────────────────────────────────────────

export function initAutoResize(element, signal) {
	const updatePlaceholder = () => {
		const isEmpty = (element.textContent || '').length === 0 &&
			!element.querySelector('.inline-attachment');
		element.dataset.empty = isEmpty ? 'true' : 'false';
	};
	element.addEventListener('input', updatePlaceholder, { signal });
	element.addEventListener('paste', () => setTimeout(updatePlaceholder, 0), { signal });
	requestAnimationFrame(updatePlaceholder);
	return updatePlaceholder;
}

// ─── Model display helper ─────────────────────────────────────────────────────

function modelDisplayName(modelId) {
	return modelId
		.replace('llamacpp::', '')
		.replace('lmstudio::', '')
		.split('/')
		.pop()
		.replace(/-/g, ' ');
}

// ─── Model list population ────────────────────────────────────────────────────

export async function loadAndPopulateModels(root, signal) {
	root._modelPickerPopulated = false;
	try {
		const response = await getModels();
		const models   = response?.data || [];

		setModelMetadata(models);

		const modelDropdown = root.querySelector('[data-dropdown="model"]');
		const menu = modelDropdown?.querySelector('.chat-dropdown-menu');
		if (!menu) return;

		menu.innerHTML = '';
		for (const model of models) {
			if (!model.id) continue;
			const btn = document.createElement('button');
			btn.type = 'button';
			btn.className = 'chat-dropdown-item';
			btn.setAttribute('role', 'option');
			btn.setAttribute('aria-selected', 'false');
			btn.dataset.value = model.id;
			const contextLength = getModelContextLength(model);
			if (contextLength) btn.dataset.contextLength = String(contextLength);

			const isLlamaCpp = model.source === 'llamacpp' || model.id.startsWith('llamacpp::');
			const badge      = isLlamaCpp ? 'GGUF' : 'LM Studio';
			const displayName = modelDisplayName(model.id);

			btn.innerHTML = `<span class="chat-dropdown-item-label">${displayName}</span><span class="chat-dropdown-item-badge">${badge}</span>`;

			btn.addEventListener('click', () => {
				menu.querySelectorAll('.chat-dropdown-item').forEach(i => {
					i.classList.remove('selected');
					i.setAttribute('aria-selected', 'false');
				});
				btn.classList.add('selected');
				btn.setAttribute('aria-selected', 'true');
				const label = modelDropdown.querySelector('.chat-dropdown-label');
				if (label) label.textContent = displayName;
				modelDropdown.classList.remove('open');
				modelDropdown.querySelector('.chat-dropdown-toggle')?.setAttribute('aria-expanded', 'false');

				const chatId = getCurrentChatId();
				if (chatId) setChatModel(chatId, model.id);
				setLastSelectedModel(model.id);

				if (root._updateLiveContext) {
					root._updateLiveContext();
				} else {
					updateContextUI(root, { usedTokens: 0 });
				}
			});

			menu.appendChild(btn);
		}

		selectModelForCurrentChat(root);
		root._modelPickerPopulated = true;

		if (root._updateLiveContext) {
			root._updateLiveContext();
		} else {
			updateContextUI(root, { usedTokens: 0 });
		}

	} catch (err) {
		console.error('Failed to load models:', err);
		root._modelPickerPopulated = true;
		if (root._updateLiveContext) {
			root._updateLiveContext();
		} else {
			updateContextUI(root, { usedTokens: 0 });
		}
	}
}

// ─── applyModel ───────────────────────────────────────────────────────────────

export function applyModel(root, modelId) {
	if (!modelId) return false;
	const modelDropdown = root.querySelector('[data-dropdown="model"]');
	if (!modelDropdown) return false;

	const items = modelDropdown.querySelectorAll('.chat-dropdown-item');
	const label = modelDropdown.querySelector('.chat-dropdown-label');
	let matched = false;

	items.forEach((item) => {
		const isMatch = item.dataset.value === modelId;
		item.classList.toggle('selected', isMatch);
		item.setAttribute('aria-selected', String(isMatch));
		if (isMatch) {
			matched = true;
			if (label) label.textContent = modelDisplayName(modelId);
		}
	});

	return matched;
}

// ─── selectModelForCurrentChat ────────────────────────────────────────────────

export function selectModelForCurrentChat(root) {
	const chatId = getCurrentChatId();
	const chatModel = chatId ? getChatModel(chatId) : null;
	const settings = SettingsStore.get();
	const candidates = [
		chatModel,
		getLastSelectedModel(),
		settings?.defaultModel || '',
	].filter(Boolean);

	for (const modelId of candidates) {
		if (!applyModel(root, modelId)) continue;
		setLastSelectedModel(modelId);
		return modelId;
	}

	return '';
}
