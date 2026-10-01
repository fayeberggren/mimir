import legacyPackTools from './legacy-tool-scope.json' with { type: 'json' };

export const DEFAULT_TOOL_SCOPE = Object.freeze({ useDefaultTools: true, tools: [], servers: [] });

export function toolKey(tool) {
	return JSON.stringify([tool.server, tool.name]);
}

export function normalizeToolScope(value) {
	const tools = new Map();
	for (const tool of Array.isArray(value?.tools) ? value.tools : []) {
		if (typeof tool?.server !== 'string' || !tool.server || typeof tool?.name !== 'string' || !tool.name) continue;
		tools.set(toolKey(tool), { server: tool.server, name: tool.name });
	}
	return {
		useDefaultTools: value?.useDefaultTools !== false,
		tools: [...tools.values()],
		servers: [...new Set((Array.isArray(value?.servers) ? value.servers : []).filter((id) => typeof id === 'string' && id))],
	};
}

export function migrateToolScope(value, servers = []) {
	const warnings = (Array.isArray(value?.migrationWarnings) ? value.migrationWarnings : []).filter((warning) => typeof warning === 'string');
	const legacy = Array.isArray(value) || (value && (Object.hasOwn(value, 'enabledPackIds') || Object.hasOwn(value, 'useDefaultPacks')));
	if (!legacy) return { scope: normalizeToolScope(value), warnings };
	const ids = Array.isArray(value) ? value : (Array.isArray(value.enabledPackIds) ? value.enabledPackIds : []);
	const defaults = !Array.isArray(value) && (value.useDefaultPacks === true || (!Object.hasOwn(value, 'useDefaultPacks') && !Array.isArray(value.enabledPackIds)));
	const scope = { useDefaultTools: defaults, tools: [], servers: [] };
	if (defaults) return { scope, warnings };
	for (const id of [...new Set(ids.filter((id) => typeof id === 'string' && id))]) {
		if (Object.hasOwn(legacyPackTools, id)) {
			scope.tools.push(...legacyPackTools[id].map((name) => ({ server: 'builtin', name })));
			continue;
		}
		const matches = servers.filter((server) => server.id !== 'builtin' && `mcp_${[...server.id].map((ch) => /[A-Za-z0-9-]/.test(ch) ? ch : '_').slice(0, 32).join('')}` === id);
		if (matches.length === 1) scope.servers.push(matches[0].id);
		else warnings.push(`Saved tool selection “${id}” could not be migrated. Choose its replacement MCP tools.`);
	}
	return { scope: normalizeToolScope(scope), warnings: [...new Set(warnings)] };
}

export function selectedTools(scope, servers) {
	const normalized = normalizeToolScope(scope);
	const selected = new Map(normalized.tools.map((tool) => [toolKey(tool), tool]));
	for (const server of servers) {
		const all = normalized.servers.includes(server.id);
		const defaults = normalized.useDefaultTools ? new Set(server.defaultTools || []) : new Set();
		for (const tool of server.tools || []) {
			if (all || defaults.has(tool.name)) {
				const reference = { server: server.id, name: tool.name };
				selected.set(toolKey(reference), reference);
			}
		}
	}
	return [...selected.values()];
}

export function hasSelectedTools(scope) {
	const normalized = normalizeToolScope(scope);
	return normalized.useDefaultTools || normalized.tools.length > 0 || normalized.servers.length > 0;
}

export function toolTitle(tool) {
	return tool?.title || tool?.annotations?.title || tool?.toolName || tool?.name || 'Tool';
}
