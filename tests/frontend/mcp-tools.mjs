import assert from 'node:assert/strict';
import { migrateToolScope, normalizeToolScope, selectedTools, hasSelectedTools } from '../../frontend/js/services/mcp.js';
import { migrateLastSelectedToolScope, getLastSelectedToolScope, getLastSelectedToolScopeWarnings, setLastSelectedToolScope } from '../../frontend/js/pages/chat/repository.js';

const builtin = { id: 'builtin', available: true, tools: [{ name: 'calculate' }, { name: 'read_file' }, { name: 'set_config' }], defaultTools: ['calculate', 'read_file'] };
const remote = { id: 'Research Server', available: false, tools: [], defaultTools: [] };
assert.equal(normalizeToolScope().useDefaultTools, true);
assert.equal(hasSelectedTools({ useDefaultTools: false, tools: [], servers: [] }), false);
assert.deepEqual(normalizeToolScope({ useDefaultTools: false, tools: [{ server: 'builtin', name: 'calculate' }, { server: 'builtin', name: 'calculate' }, null], servers: ['Research Server', 'Research Server'] }), {
	useDefaultTools: false, tools: [{ server: 'builtin', name: 'calculate' }], servers: ['Research Server'],
});
assert.deepEqual(selectedTools({ useDefaultTools: true, tools: [{ server: 'builtin', name: 'set_config' }, { server: 'Research Server', name: 'search' }] }, [builtin, remote]), [
	{ server: 'builtin', name: 'set_config' }, { server: 'Research Server', name: 'search' },
	{ server: 'builtin', name: 'calculate' }, { server: 'builtin', name: 'read_file' },
]);
assert.deepEqual(selectedTools({ useDefaultTools: false, servers: ['builtin'] }, [builtin]), builtin.tools.map(({ name }) => ({ server: 'builtin', name })));
assert.equal(hasSelectedTools({ useDefaultTools: false, servers: ['Research Server'] }), true);
assert.deepEqual(migrateToolScope(['calculator', 'mcp_Research_Server'], [builtin, remote]), {
	scope: { useDefaultTools: false, tools: [{ server: 'builtin', name: 'calculate' }, { server: 'builtin', name: 'calculate_batch' }], servers: ['Research Server'] }, warnings: [],
});
assert.equal(migrateToolScope({ useDefaultPacks: true, enabledPackIds: ['unknown'] }).warnings.length, 0);
for (const legacy of [['unknown'], ['constructor'], ['mcp_a_b']]) {
	const migrated = migrateToolScope(legacy, [{ id: 'a b' }, { id: 'a_b' }]);
	assert.equal(migrated.warnings.length, 1);
	assert.equal(migrated.scope.useDefaultTools, false);
}

const originalStorage = globalThis.localStorage;
const stored = new Map();
globalThis.localStorage = { getItem: (key) => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value), removeItem: (key) => stored.delete(key) };
try {
	localStorage.setItem('mimir:lastToolScope', JSON.stringify(['calculator', 'mcp_Research_Server', 'custom']));
	migrateLastSelectedToolScope([builtin, remote]);
	assert.deepEqual(getLastSelectedToolScope().servers, ['Research Server']);
	assert.equal(getLastSelectedToolScopeWarnings().length, 1);
	migrateLastSelectedToolScope([builtin, remote]);
	assert.equal(getLastSelectedToolScopeWarnings().length, 1, 'a repeated migration retains its warning');
	setLastSelectedToolScope({ useDefaultTools: false, tools: [], servers: [] });
	assert.deepEqual(getLastSelectedToolScopeWarnings(), [], 'an explicit replacement clears migration warnings');
} finally { globalThis.localStorage = originalStorage; }
