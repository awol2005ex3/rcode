#!/usr/bin/env node
// Minimal fake ACP agent for verifying rcode's ACP client end to end.
// Speaks JSON-RPC 2.0 over stdio, one message per line.
//
// Protocol exercised:
//   initialize       -> returns protocolVersion 1 + agentInfo
//   session/new     -> returns a sessionId
//   session/prompt  -> streams session/update notifications, then returns stopReason
//   fs/read_text_file  <- client calls this (answered with a fixed body)
//   fs/write_text_file <- client calls this (acknowledged)
//
// Usage: node fake-acp-agent.mjs [workspaceDir]

import readline from 'node:readline';

const workspace = process.argv[2] || process.cwd();

const rl = readline.createInterface({ input: process.stdin });
const pending = new Map();
let nextId = 1000;

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + '\n');
}

function notify(sessionId, update) {
  send({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update } });
}

function reply(id, result) {
  send({ jsonrpc: '2.0', id, result });
}

function replyError(id, code, message) {
  send({ jsonrpc: '2.0', id, error: { code, message } });
}

async function callClient(method, params) {
  const id = nextId++;
  return new Promise((resolve) => {
    pending.set(id, resolve);
    send({ jsonrpc: '2.0', id, method, params });
  });
}

rl.on('line', async (line) => {
  const text = line.trim();
  if (!text) return;
  let msg;
  try {
    msg = JSON.parse(text);
  } catch {
    return;
  }

  // A request from the client (rcode) that this agent must answer.
  if (msg.method && msg.id !== undefined) {
    switch (msg.method) {
      case 'initialize':
        reply(msg.id, {
          protocolVersion: 1,
          agentCapabilities: { loadSession: false, promptCapabilities: { image: false } },
          agentInfo: { name: 'fake-acp-agent', title: '假 ACP agent', version: '0.1.0' },
          authMethods: [],
        });
        return;
      case 'session/new':
        reply(msg.id, { sessionId: 'fake-session-1' });
        return;
      case 'session/prompt': {
        const sessionId = msg.params?.sessionId || 'fake-session-1';
        const text0 = msg.params?.prompt?.[0]?.text || '';
        // Stream the agent's own output as ACP would.
        notify(sessionId, {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: '收到任务：' },
        });
        notify(sessionId, {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: text0.slice(0, 40) },
        });
        notify(sessionId, {
          sessionUpdate: 'agent_thought_chunk',
          content: { type: 'text', text: '先看看工作区里有什么' },
        });
        notify(sessionId, {
          sessionUpdate: 'tool_call',
          toolCallId: 'tc-1',
          title: 'read_file',
          kind: 'read',
          status: 'pending',
          rawInput: { path: 'README.md' },
        });
        // Ask the client for permission before the (simulated) write.
        const perm = await callClient('session/request_permission', {
          sessionId,
          toolCall: { toolCallId: 'tc-1', title: 'write_file', kind: 'edit' },
          options: [
            { optionId: 'allow', name: '允许', kind: 'allow_once' },
            { optionId: 'reject', name: '拒绝', kind: 'reject_once' },
          ],
        });
        const allowed = perm?.outcome?.outcome === 'selected';
        notify(sessionId, {
          sessionUpdate: 'tool_call_update',
          toolCallId: 'tc-1',
          status: allowed ? 'completed' : 'failed',
          content: [{ type: 'text', text: allowed ? '已写入' : '被拒绝' }],
        });
        // Exercise the client's fs methods.
        await callClient('fs/read_text_file', { sessionId, path: 'README.md' });
        await callClient('fs/write_text_file', {
          sessionId,
          path: 'acp-touched.txt',
          content: 'written by the fake ACP agent\n',
        });
        notify(sessionId, {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: '任务已完成。' },
        });
        reply(msg.id, { stopReason: 'end_turn' });
        return;
      }
      case 'session/cancel':
        return; // notification
      default:
        replyError(msg.id, -32601, `fake agent does not implement ${msg.method}`);
        return;
    }
  }

  // A response to a request this agent made (e.g. request_permission).
  if (msg.id !== undefined && msg.method === undefined) {
    const resolver = pending.get(msg.id);
    if (resolver) {
      pending.delete(msg.id);
      resolver(msg.result);
    }
  }
});

process.stderr.write(`fake-acp-agent ready (workspace: ${workspace})\n`);
