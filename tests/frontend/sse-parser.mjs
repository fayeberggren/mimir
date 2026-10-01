import assert from 'node:assert/strict';
import { streamTask } from '../../frontend/js/core/http.js';

const originalFetch = globalThis.fetch;
try {
	const encoder = new TextEncoder();
	const chunks = [];
	let doneCount = 0;
	globalThis.fetch = async (url) => String(url).endsWith('/stream')
		? new Response(new ReadableStream({ start(controller) {
			for (const frame of ['data: {"value":1}\r', '\n\r\ndata: {"value":2}\r\n\r\n', 'data: [DONE]\r\n\r\n']) controller.enqueue(encoder.encode(frame));
			controller.close();
		} }))
		: Response.json({ status: 'completed' });
	await streamTask('test', 0, (chunk) => chunks.push(chunk), null, () => { doneCount++; });
	assert.deepEqual(chunks, [{ value: 1 }, { value: 2 }], 'SSE must accept split CRLF frame boundaries');
	assert.equal(doneCount, 1);
	for (const firstEnding of ['\r\n', '\r', '\n']) {
		for (const secondEnding of ['\r\n', '\r', '\n']) {
			if (firstEnding === '\r' && secondEnding === '\n') continue; // Together these form one CRLF line ending.
			const received = [];
			globalThis.fetch = async () => new Response(`data: {"value":1}${firstEnding}${secondEnding}data: [DONE]${firstEnding}${secondEnding}`);
			await streamTask('test', 0, (chunk) => received.push(chunk));
			assert.deepEqual(received, [{ value: 1 }], 'SSE must accept CR, LF, CRLF and mixed line endings');
		}
	}
	globalThis.fetch = async () => new Response('data: {"value":1}\n\ndata: [DONE]\n\n');
	await assert.rejects(streamTask('test', 0, () => { throw new Error('renderer failed'); }), /renderer failed/);
} finally {
	globalThis.fetch = originalFetch;
}
