import { getMcpServers } from '../../core/http.js';
import { DEFAULT_TOOL_SCOPE, normalizeToolScope, selectedTools, toolKey, toolTitle } from '../../services/mcp.js';
import {
	getCurrentChatId, getChatToolScope, getChatToolScopeWarnings, setChatToolScope,
	getLastSelectedToolScope, getLastSelectedToolScopeWarnings, setLastSelectedToolScope,
	migrateLastSelectedToolScope,
} from './repository.js';

function checkbox(labelText, description, checked, onChange, signal) {
	const label = document.createElement('label');
	label.className = 'chat-tool-toggle';
	const input = document.createElement('input');
	input.type = 'checkbox';
	input.checked = checked;
	input.addEventListener('change', onChange, { signal });
	const mark = document.createElement('span');
	mark.className = 'chat-tool-check';
	mark.setAttribute('aria-hidden', 'true');
	mark.innerHTML = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6L9 17l-5-5" /></svg>';
	const copy = document.createElement('span');
	copy.className = 'chat-tool-copy';
	const title = document.createElement('span');
	title.className = 'chat-tool-label';
	title.textContent = labelText;
	copy.appendChild(title);
	if (description) {
		const detail = document.createElement('span');
		detail.className = 'chat-tool-description';
		detail.textContent = description;
		copy.appendChild(detail);
	}
	label.append(input, mark, copy);
	return { label, input };
}

export async function initTools(root, signal) {
	const dropdown = root.querySelector('[data-dropdown="tools"]');
	const menu = dropdown?.querySelector('.chat-dropdown-menu');
	if (!menu) return;
	let servers = [];
	const placeMenu = () => {
		if (!dropdown.classList.contains('open')) return;
		const anchor = dropdown.getBoundingClientRect();
		menu.style.left = `${Math.max(16 - anchor.left, Math.min(0, innerWidth - 16 - anchor.left - menu.offsetWidth))}px`;
		menu.style.maxHeight = `${Math.max(48, Math.min(innerHeight * 0.6, 480, anchor.top - 16))}px`;
	};
	dropdown.querySelector('.chat-dropdown-toggle')?.addEventListener('click', placeMenu, { signal });
	window.addEventListener('resize', placeMenu, { signal });
	const scope = () => getCurrentChatId() ? getChatToolScope(getCurrentChatId()) : (getLastSelectedToolScope() || DEFAULT_TOOL_SCOPE);
	const save = (next) => {
		if (getCurrentChatId()) setChatToolScope(getCurrentChatId(), next);
		else setLastSelectedToolScope(next);
		syncSelection();
		root._updateLiveContext?.();
	};
	const text = (message, className = 'chat-tool-empty') => {
		const element = document.createElement('div');
		element.className = className;
		element.textContent = message;
		return element;
	};
	const syncSelection = () => {
		if (signal?.aborted) return;
		const focusedKey = menu.contains(document.activeElement) ? document.activeElement?.dataset?.toolKey : null;
		const current = normalizeToolScope(scope());
		const warnings = getCurrentChatId() ? getChatToolScopeWarnings(getCurrentChatId()) : getLastSelectedToolScopeWarnings();
		if (getCurrentChatId()) setLastSelectedToolScope(current, warnings);
		const enabled = selectedTools(current, servers);
		const enabledKeys = new Set(enabled.map(toolKey));
		menu.replaceChildren();
		const defaults = checkbox('Use default tools', 'Default tools are included alongside your selections.', current.useDefaultTools, (event) => {
			save({ ...current, useDefaultTools: event.target.checked });
		}, signal);
		defaults.input.dataset.toolKey = 'defaults';
		menu.append(defaults.label, text(`${enabled.length} tool${enabled.length === 1 ? '' : 's'} selected for the next message`, 'chat-tool-selection-status'));
		for (const warning of warnings) menu.appendChild(text(warning, 'chat-tool-warning'));
		const groups = [...servers];
		for (const id of new Set([...current.servers, ...current.tools.map((tool) => tool.server)])) {
			if (!groups.some((server) => server.id === id)) groups.push({ id, title: id, available: false, tools: [], error: 'Server is not configured. Its saved selections are retained.' });
		}
		for (const server of groups) {
			const group = document.createElement('fieldset');
			group.className = 'chat-tool-server';
			const heading = document.createElement('legend');
			heading.textContent = server.title || server.id;
			group.appendChild(heading);
			const tools = [...(server.tools || [])];
			for (const reference of current.tools.filter((tool) => tool.server === server.id)) {
				if (!tools.some((tool) => tool.name === reference.name)) tools.push({ name: reference.name, unavailable: true });
			}
			const selectedCount = tools.filter((tool) => enabledKeys.has(toolKey({ server: server.id, name: tool.name }))).length;
			const allSelected = current.servers.includes(server.id);
			const all = checkbox(`All tools from ${server.title || server.id}`, server.available ? `${tools.length} tools available` : (server.error || 'Server unavailable; selections are retained.'), allSelected, (event) => {
				if (event.target.checked) save({ ...current, servers: [...current.servers, server.id] });
				else {
					const remainingServers = current.servers.filter((id) => id !== server.id);
					save({ useDefaultTools: false, servers: remainingServers, tools: enabled.filter((tool) => tool.server !== server.id && !remainingServers.includes(tool.server)) });
				}
			}, signal);
			all.input.indeterminate = !allSelected && selectedCount > 0;
			all.input.dataset.toolKey = `server:${server.id}`;
			group.appendChild(all.label);
			for (const tool of tools) {
				const reference = { server: server.id, name: tool.name };
				const key = toolKey(reference);
				const choice = checkbox(toolTitle(tool), tool.unavailable ? 'Tool unavailable; saved selection retained.' : tool.description, enabledKeys.has(key), (event) => {
					if (event.target.checked) save({ ...current, tools: [...current.tools, reference] });
					else {
						const remainingServers = current.servers.filter((id) => id !== server.id);
						save({ useDefaultTools: false, servers: remainingServers, tools: enabled.filter((tool) => toolKey(tool) !== key && !remainingServers.includes(tool.server)) });
					}
				}, signal);
				choice.input.dataset.toolKey = key;
				group.appendChild(choice.label);
			}
			menu.appendChild(group);
		}
		if (!groups.length) menu.appendChild(text('No MCP servers available.'));
		dropdown.classList.toggle('has-enabled-tools', enabled.length > 0 || current.servers.length > 0);
		dropdown.querySelector('.chat-dropdown-toggle')?.setAttribute('aria-label', `Tools: ${enabled.length} selected`);
		if (focusedKey) [...menu.querySelectorAll('input')].find((input) => input.dataset.toolKey === focusedKey)?.focus();
		placeMenu();
	};
	const reload = async () => {
		try {
			const data = await getMcpServers({ signal });
			if (signal?.aborted) return;
			servers = Array.isArray(data?.servers) ? data.servers : [];
			migrateLastSelectedToolScope(servers);
			syncSelection();
		} catch (error) {
			if (signal?.aborted || error?.name === 'AbortError') return;
			menu.replaceChildren(text(`Could not load MCP servers: ${error.message}`));
		}
	};
	root._syncToolPicker = syncSelection;
	root._reloadToolPicker = reload;
	await reload();
}
