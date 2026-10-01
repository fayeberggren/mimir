import assert from 'node:assert/strict';
import { createNewChat, deleteChat, ensureChatLoaded, getChatById, getChats, loadChats, saveChatsAwaitable } from '../../frontend/js/pages/chat/repository.js';

const originalFetch = globalThis.fetch;
const pending = new Map();
try {
	globalThis.fetch = async (url, options = {}) => {
		if (options.method) return Response.json(options.body ? JSON.parse(options.body) : { success: true });
		if (url === '/api/chats') {
			return Response.json({ chats: [{ id: 'older', title: 'Existing', createdAt: 1, updatedAt: 1 }], currentChatId: 'older', pins: [] });
		}
		return new Promise((resolve) => pending.set(url, resolve));
	};
	await loadChats();
	const loading = ensureChatLoaded('older');
	const newer = createNewChat();
	pending.get('/api/chats/older')(Response.json({ id: 'older', title: 'Loaded', graph: { nodes: {}, rootId: null, leafId: null } }));
	await loading;
	assert.equal(getChatById(newer.id)?.id, newer.id, 'loading an older chat must not replace a newly inserted chat');
	assert.equal(getChats().filter((chat) => chat.id === 'older').length, 1);

	const reloading = ensureChatLoaded('older', { force: true });
	deleteChat('older');
	pending.get('/api/chats/older')(Response.json({ id: 'older', title: 'Deleted', graph: { nodes: {}, rootId: null, leafId: null } }));
	assert.equal(await reloading, null, 'a late response must not resurrect a deleted chat');
	assert.equal(getChatById('older'), undefined);
	await saveChatsAwaitable();

} finally {
	globalThis.fetch = originalFetch;
}
