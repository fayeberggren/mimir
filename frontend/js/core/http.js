const API_BASE = '/api';

export function apiUrl(endpoint) {
	return `${API_BASE}${endpoint}`;
}

async function handleUnauthorizedResponse(response) {
	if (response.status !== 401) return false;
	let sessionExpired = false;
	try {
		const body = await response.clone().json();
		sessionExpired = body?.error === 'Not authenticated' || body?.error === 'Invalid session';
	} catch {}
	if (!sessionExpired) return false;
	try {
		const { redirectToLogin } = await import('../services/auth.js');
		redirectToLogin({ broadcast: true });
	} catch {
		localStorage.removeItem('mimir:sessionToken');
		window.location.replace('/login.html');
	}
	return true;
}

async function throwResponseError(response) {
	if (await handleUnauthorizedResponse(response)) {
		throw new Error('Session expired');
	}
	const error = await response.json().catch(() => ({}));
	const errMsg = typeof error.error === 'object' && error.error !== null
		? (error.error.message || JSON.stringify(error.error))
		: error.error;
	const problemMsg = error.detail || error.title;
	throw new Error(errMsg || problemMsg || `HTTP ${response.status}`);
}

export async function requestJson(endpoint, options = {}) {
	const headers = { ...options.headers };
	if (options.body && !headers['Content-Type'] && !headers['content-type']) {
		headers['Content-Type'] = 'application/json';
	}

	const response = await fetch(apiUrl(endpoint), { ...options, headers });
	if (!response.ok) {
		await throwResponseError(response);
	}
	return response.json();
}

export async function requestText(endpoint, options = {}) {
	const response = await fetch(apiUrl(endpoint), options);
	if (!response.ok) {
		await throwResponseError(response);
	}
	return response.text();
}

export async function fetchWithSession(endpoint, options = {}) {
	const response = await fetch(apiUrl(endpoint), options);
	if (await handleUnauthorizedResponse(response)) {
		throw new Error('Session expired');
	}
	return response;
}

export async function getModels() {
	return requestJson('/models');
}

export async function countChatTokens(payload, options = {}) {
	return requestJson('/chat/token-count', {
		method: 'POST',
		body: JSON.stringify(payload),
		...options,
	});
}

export async function submitGenerationTask(payload, options = {}) {
	return requestJson('/tasks/generate', {
		method: 'POST',
		body: JSON.stringify(payload),
		...options,
	});
}

export async function getTaskStatus(taskId) {
	return requestJson(`/tasks/${encodeURIComponent(taskId)}`);
}

function emitSseFrame(frame, onChunk, onDone) {
	const lines = frame.split(/\r\n|\r|\n/);
	const dataLines = [];
	for (const line of lines) {
		if (line.startsWith('data:')) {
			dataLines.push(line.slice(5).replace(/^ /, ''));
		}
	}
	if (dataLines.length === 0) return false;

	const payload = dataLines.join('\n');
	if (payload === '[DONE]') {
		if (onDone) onDone();
		return true;
	}

	let parsed;
	try {
		parsed = JSON.parse(payload);
	} catch {
		// Ignore malformed SSE frames.
		return false;
	}
	onChunk(parsed);
	return false;
}

async function streamEventEndpoint(endpoint, resumeOffset, onChunk, signal = null, onDone = null, statusLoader = null) {
	const response = await fetch(apiUrl(endpoint), {
		headers: resumeOffset > 0 ? { 'X-Chunk-Offset': String(resumeOffset) } : {},
		signal,
	});
	if (!response.ok) {
		await throwResponseError(response);
	}
	if (!response.body) {
		throw new Error('Generation stream body is unavailable');
	}

	const reader = response.body.getReader();
	const decoder = new TextDecoder();
	let buffer = '';

	try {
		while (true) {
			const { value, done } = await reader.read();
			buffer += decoder.decode(value || new Uint8Array(), { stream: !done });

			let delimiter = /(?:\r\n|\r(?!\n)|\n){2}/.exec(buffer);
			while (delimiter) {
				const frame = buffer.slice(0, delimiter.index);
				buffer = buffer.slice(delimiter.index + delimiter[0].length);
				if (emitSseFrame(frame, onChunk, onDone)) {
					await reader.cancel().catch(() => {});
					return;
				}
				delimiter = /(?:\r\n|\r(?!\n)|\n){2}/.exec(buffer);
			}

			if (done) {
				if (buffer.trim() && emitSseFrame(buffer, onChunk, onDone)) return;
				const status = statusLoader ? await statusLoader().catch(() => null) : null;
				const taskStatus = status?.status || '';
				if (taskStatus === 'failed') {
					throw new Error(status?.error || 'Generation failed');
				}
				if (taskStatus === 'completed' && onDone) onDone();
				return;
			}
		}
	} catch (error) {
		if (signal?.aborted) {
			throw new DOMException('Aborted', 'AbortError');
		}
		throw error;
	} finally {
		await reader.cancel().catch(() => {});
		reader.releaseLock();
	}
}

export async function streamTask(taskId, resumeOffset, onChunk, signal = null, onDone = null) {
	return streamEventEndpoint(
		`/tasks/${encodeURIComponent(taskId)}/stream`,
		resumeOffset,
		onChunk,
		signal,
		onDone,
		() => getTaskStatus(taskId),
	);
}

export async function cancelTask(taskId, options = {}) {
	if (!taskId) return { status: 'cancelled', task_id: '' };

	const { unload = false } = options;
	const endpoint = `/tasks/${encodeURIComponent(taskId)}/cancel`;

	if (unload) {
		try {
			await fetch(apiUrl(endpoint), {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: '{}',
				keepalive: true,
			});
			return { status: 'cancelled', task_id: taskId, queued: true };
		} catch {
			return { status: 'cancel_failed', task_id: taskId };
		}
	}

	return requestJson(endpoint, { method: 'POST' });
}

export async function listTasks() {
	return requestJson('/tasks');
}

export async function getTaskByChat(chatId) {
	const response = await fetch(apiUrl(`/tasks/by-chat?chat_id=${encodeURIComponent(chatId)}`));
	if (await handleUnauthorizedResponse(response)) {
		return null;
	}
	const body = await response.json().catch(() => ({}));
	if (body?.found === false || body?.status === 'none') return null;
	if (!response.ok) {
		const errMsg = typeof body.error === 'string' ? body.error : `HTTP ${response.status}`;
		throw new Error(errMsg);
	}
	return body;
}

export async function getSettings() {
	return requestJson('/config/settings');
}

export async function updateSettings(settings, options = {}) {
	return requestJson('/config/settings', {
		method: 'PUT',
		body: JSON.stringify(settings),
		...options,
	});
}

export async function getChatsData() {
	return requestJson('/chats');
}

export async function saveChatsData(data) {
	return requestJson('/chats', {
		method: 'PUT',
		body: JSON.stringify(data),
	});
}

export async function getChatData(chatId) {
	return requestJson(`/chats/${encodeURIComponent(chatId)}`);
}

export async function saveChatData(chatId, data) {
	return requestJson(`/chats/${encodeURIComponent(chatId)}`, {
		method: 'PUT',
		body: JSON.stringify(data),
	});
}

export async function deleteChatData(chatId) {
	return requestJson(`/chats/${encodeURIComponent(chatId)}`, {
		method: 'DELETE',
	});
}

export async function generateAiTitle(params) {
	return requestJson('/chat/generate-title', {
		method: 'POST',
		body: JSON.stringify(params),
	});
}

export async function generateResearchPlan(params, options = {}) {
	return requestJson('/chat/generate-research-plan', {
		method: 'POST',
		body: JSON.stringify(params),
		...options,
	});
}

export async function getMcpServers(options = {}) {
	return requestJson('/mcp/servers', options);
}

export async function reloadMcpServers(options = {}) {
	return requestJson('/mcp/reload', { ...options, method: 'POST' });
}

export async function listMcpApprovals(taskId = '', options = {}) {
	const suffix = taskId ? `?task_id=${encodeURIComponent(taskId)}` : '';
	return requestJson(`/mcp/approvals${suffix}`, options);
}

export async function approveMcpApproval(approvalId, content, note = '', options = {}) {
	return requestJson(`/mcp/approvals/${encodeURIComponent(approvalId)}/approve`, {
		...options,
		method: 'POST',
		body: JSON.stringify({ note, ...(content === undefined ? {} : { content }) }),
	});
}

export async function denyMcpApproval(approvalId, note = '', options = {}) {
	return requestJson(`/mcp/approvals/${encodeURIComponent(approvalId)}/deny`, {
		...options,
		method: 'POST',
		body: JSON.stringify({ note }),
	});
}

export async function callMcpTool(params, options = {}) {
	return requestJson('/mcp/call', {
		...options,
		method: 'POST',
		body: JSON.stringify(params || {}),
	});
}
