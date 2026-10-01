import assert from 'node:assert/strict';
import { getResolvedToolCalls } from '../../frontend/js/pages/chat/reasoning-parts.js';

const phaseCall = { id: 'approval-phase', status: 'waiting_approval', approval: { id: 'approval' } };
const phaseNode = { revisionTrace: { modelOutputs: [{ id: 'evidence', toolCalls: [phaseCall] }] } };
assert.equal(getResolvedToolCalls(phaseNode)[0].approval.id, 'approval');
phaseNode.toolCalls = [phaseCall];
phaseNode.revisionTrace.modelOutputs[0].toolCalls = [{ id: phaseCall.id, status: 'completed' }];
assert.equal(getResolvedToolCalls(phaseNode).length, 1);
assert.equal(getResolvedToolCalls(phaseNode)[0].status, 'completed');
assert.equal(getResolvedToolCalls(phaseNode)[0].approval, undefined);
