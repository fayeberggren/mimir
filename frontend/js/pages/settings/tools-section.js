import { getMcpServers, reloadMcpServers } from '../../core/http.js';

function setValue(root, selector, value) {
	const element = root.querySelector(selector);
	if (element && value != null) element.value = value;
}

function enhanceThemedSelect(select) {
	if (!select || select.dataset.themedSelect === 'true') return;
	select.dataset.themedSelect = 'true';
	select.classList.add('settings-native-select-hidden');

	const wrapper = document.createElement('div');
	wrapper.className = 'settings-themed-select';

	const button = document.createElement('button');
	button.type = 'button';
	button.className = 'settings-themed-select-button';
	button.setAttribute('aria-haspopup', 'listbox');
	button.setAttribute('aria-expanded', 'false');

	const label = document.createElement('span');
	label.className = 'settings-themed-select-label';
	const arrow = document.createElement('span');
	arrow.className = 'settings-themed-select-arrow';
	arrow.setAttribute('aria-hidden', 'true');
	button.append(label, arrow);

	const menu = document.createElement('div');
	menu.className = 'settings-themed-select-menu';
	menu.setAttribute('role', 'listbox');
	menu.hidden = true;

	const close = () => {
		menu.hidden = true;
		button.setAttribute('aria-expanded', 'false');
	};

	const refresh = () => {
		const selected = [...select.options].find((option) => option.value === select.value) || select.options[0];
		label.textContent = selected?.textContent || '';
		menu.querySelectorAll('.settings-themed-select-option').forEach((optionButton) => {
			const selectedOption = optionButton.dataset.value === select.value;
			optionButton.classList.toggle('selected', selectedOption);
			optionButton.setAttribute('aria-selected', String(selectedOption));
		});
	};

	for (const option of select.options) {
		const optionButton = document.createElement('button');
		optionButton.type = 'button';
		optionButton.className = 'settings-themed-select-option';
		optionButton.dataset.value = option.value;
		optionButton.textContent = option.textContent;
		optionButton.setAttribute('role', 'option');
		optionButton.addEventListener('click', () => {
			select.value = option.value;
			select.dispatchEvent(new Event('change', { bubbles: true }));
			refresh();
			close();
			button.focus();
		});
		menu.appendChild(optionButton);
	}

	button.addEventListener('click', (event) => {
		event.stopPropagation();
		const opening = menu.hidden;
		document.querySelectorAll('.settings-themed-select-menu').forEach((openMenu) => {
			if (openMenu !== menu) openMenu.hidden = true;
		});
		menu.hidden = !opening;
		button.setAttribute('aria-expanded', String(opening));
		if (opening) {
			menu.querySelector('.settings-themed-select-option.selected')?.focus();
		}
	});

	button.addEventListener('keydown', (event) => {
		if (event.key === 'Escape') close();
		if (event.key === 'ArrowDown' || event.key === 'Enter' || event.key === ' ') {
			event.preventDefault();
			menu.hidden = false;
			button.setAttribute('aria-expanded', 'true');
			menu.querySelector('.settings-themed-select-option.selected, .settings-themed-select-option')?.focus();
		}
	});

	menu.addEventListener('keydown', (event) => {
		const options = [...menu.querySelectorAll('.settings-themed-select-option')];
		const index = options.indexOf(document.activeElement);
		if (event.key === 'Escape') {
			event.preventDefault();
			close();
			button.focus();
		} else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
			event.preventDefault();
			const next = event.key === 'ArrowDown' ? index + 1 : index - 1;
			options[(next + options.length) % options.length]?.focus();
		}
	});

	select.addEventListener('change', refresh);
	select.insertAdjacentElement('afterend', wrapper);
	wrapper.append(button, menu);
	select._mimirThemedSelectRefresh = refresh;
	refresh();
}

document.addEventListener('click', () => {
	document.querySelectorAll('.settings-themed-select-menu').forEach((menu) => {
		menu.hidden = true;
		menu.closest('.settings-themed-select')?.querySelector('.settings-themed-select-button')?.setAttribute('aria-expanded', 'false');
	});
});

function renderServerList(container, servers) {
	container.replaceChildren();
	if (!servers.length) {
		const empty = document.createElement('div');
		empty.className = 'settings-placeholder';
		empty.textContent = 'No MCP servers configured.';
		container.appendChild(empty);
		return;
	}
	for (const server of servers) {
		const card = document.createElement('section');
		card.className = 'settings-mcp-server';
		const title = document.createElement('h3');
		title.textContent = server.title || server.id;
		const status = document.createElement('p');
		status.className = 'settings-mcp-status';
		status.textContent = `${server.available ? 'Available' : 'Unavailable'} · ${server.transport || 'MCP'}`;
		card.append(title, status);
		if (server.error) {
			const error = document.createElement('p');
			error.textContent = server.error;
			card.appendChild(error);
		}
		const tools = Array.isArray(server.tools) ? server.tools : [];
		const details = document.createElement('details');
		const summary = document.createElement('summary');
		summary.textContent = `${tools.length} tool${tools.length === 1 ? '' : 's'}`;
		details.appendChild(summary);
		const list = document.createElement('ul');
		list.className = 'settings-mcp-tools';
		for (const tool of tools) {
			const item = document.createElement('li');
			const name = document.createElement('strong');
			name.textContent = tool.title || tool.annotations?.title || tool.name;
			item.appendChild(name);
			if (tool.description) {
				const description = document.createElement('p');
				description.textContent = tool.description;
				item.appendChild(description);
			}
			list.appendChild(item);
		}
		details.appendChild(list);
		card.appendChild(details);
		container.appendChild(card);
	}
}

export function mountToolsSection(root, signal) {
	const listEl = root.querySelector('#mcp-servers-list');
	const reloadBtn = root.querySelector('#reload-mcp-servers');
	const statusEl = root.querySelector('#mcp-servers-status');
	const defaultWorkingDirectoryInput = root.querySelector('#ai-tools-working-directory-input');
	const weatherLocationInput = root.querySelector('#weather-location-input');
	const weatherMeasurementSystemSelect = root.querySelector('#weather-measurement-system');
	const weatherCustomUnits = root.querySelector('#weather-custom-units');
	const weatherUnitTemperature = root.querySelector('#weather-unit-temperature');
	const weatherUnitWindSpeed = root.querySelector('#weather-unit-wind-speed');
	const weatherUnitPrecipitation = root.querySelector('#weather-unit-precipitation');

	[
		weatherMeasurementSystemSelect,
		weatherUnitTemperature,
		weatherUnitWindSpeed,
		weatherUnitPrecipitation,
	].forEach(enhanceThemedSelect);

	const renderWeatherCustomUnits = () => {
		if (weatherCustomUnits) {
			weatherCustomUnits.hidden = weatherMeasurementSystemSelect?.value !== 'custom';
		}
	};

	weatherMeasurementSystemSelect?.addEventListener('change', renderWeatherCustomUnits, { signal });

	let renderRevision = 0;
	const render = async (reload = false) => {
		if (!listEl || signal?.aborted) return;
		const revision = ++renderRevision;
		if (statusEl) statusEl.textContent = reload ? 'Reloading servers…' : 'Loading servers…';
		if (reloadBtn) reloadBtn.disabled = true;
		try {
			const data = reload ? await reloadMcpServers({ signal }) : await getMcpServers({ signal });
			if (signal?.aborted || revision !== renderRevision) return;
			renderServerList(listEl, Array.isArray(data?.servers) ? data.servers : []);
			if (statusEl) statusEl.textContent = reload ? 'Servers reloaded.' : '';
		} catch (error) {
			if (signal?.aborted || revision !== renderRevision) return;
			if (statusEl) statusEl.textContent = `Could not load MCP servers: ${error.message}`;
		} finally {
			if (!signal?.aborted && revision === renderRevision && reloadBtn) reloadBtn.disabled = false;
		}
	};
	reloadBtn?.addEventListener('click', () => render(true), { signal });

	render(false);

	return {
		populate(settings) {
			if (!settings) return;
			setValue(root, '#ai-tools-working-directory-input', settings.aiToolsDefaultWorkingDirectory);
			setValue(root, '#weather-location-input', settings.weatherLocation || '');
			setValue(root, '#weather-measurement-system', settings.weatherMeasurementSystem || 'metric');
			setValue(root, '#weather-unit-temperature', settings.weatherCustomUnits?.temperature || 'celsius');
			setValue(root, '#weather-unit-wind-speed', settings.weatherCustomUnits?.windSpeed || 'kmh');
			setValue(root, '#weather-unit-precipitation', settings.weatherCustomUnits?.precipitation || 'mm');
			[
				weatherMeasurementSystemSelect,
				weatherUnitTemperature,
				weatherUnitWindSpeed,
				weatherUnitPrecipitation,
			].forEach((select) => select?._mimirThemedSelectRefresh?.());
			renderWeatherCustomUnits();
		},
		read() {
			return {
				aiToolsDefaultWorkingDirectory: defaultWorkingDirectoryInput?.value?.trim() ?? '',
				weatherLocation: weatherLocationInput?.value?.trim() ?? '',
				weatherMeasurementSystem: weatherMeasurementSystemSelect?.value || 'metric',
				weatherCustomUnits: {
					temperature: weatherUnitTemperature?.value || 'celsius',
					windSpeed: weatherUnitWindSpeed?.value || 'kmh',
					precipitation: weatherUnitPrecipitation?.value || 'mm',
				},
			};
		},
		refresh: () => render(false),
	};
}
