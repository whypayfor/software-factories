#!/usr/bin/env python3
"""Fake ACP agent used by the guest tests. Standard library only."""

import json
import os
import sys

SESSION_ID = "ses_fake"
PERMISSION_REQUEST_ID = 1001
current_model = "default"
active_session_id = SESSION_ID
conversations = {}
ready_failures_remaining = 0
server_unavailable = False


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def respond(request_id, result):
    send({"jsonrpc": "2.0", "id": request_id, "result": result})


def error(request_id, code, message):
    send({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


def notify(update):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": active_session_id, "update": update},
    })


def message_chunk(text):
    notify({
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text},
    })


def thought_chunk(text):
    notify({
        "sessionUpdate": "agent_thought_chunk",
        "content": {"type": "text", "text": text},
    })


def config_options():
    return [{
        "id": "model",
        "name": "Model",
        "type": "select",
        "currentValue": current_model,
        "options": [
            {"value": "default", "name": "Default"},
            {"value": "sf/test-model", "name": "SF test model"},
        ],
    }]


def prompt_text(params):
    blocks = params.get("prompt", [])
    for block in blocks:
        if block.get("type") == "text":
            return block.get("text", "")
    return ""


def load_conversations():
    path = os.environ.get("SF_FAKE_AGENT_SESSIONS_FILE")
    if not path or not os.path.exists(path):
        return {}
    with open(path) as handle:
        data = json.load(handle)
    if isinstance(data, dict):
        return data
    return {}


def save_conversations():
    path = os.environ.get("SF_FAKE_AGENT_SESSIONS_FILE")
    if not path:
        return
    temporary = f"{path}.{os.getpid()}.tmp"
    with open(temporary, "w") as handle:
        json.dump(conversations, handle)
    os.replace(temporary, path)


def log_ready(outcome):
    path = os.environ.get("SF_FAKE_AGENT_READY_LOG")
    if not path:
        return
    with open(path, "a") as handle:
        handle.write(outcome + "\n")


def advertised_capabilities():
    raw = os.environ.get("SF_FAKE_AGENT_CAPABILITIES")
    if raw is None:
        raw = "resume,load"
    return {part.strip() for part in raw.split(",") if part.strip()}


def agent_capabilities():
    capabilities = {}
    advertised = advertised_capabilities()
    if "load" in advertised:
        capabilities["loadSession"] = True
    if "resume" in advertised:
        capabilities["sessionCapabilities"] = {"resume": {}}
    return capabilities


def replay_updates():
    notify({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_replayed",
        "title": "Replayed tool",
        "kind": "execute",
        "status": "completed",
    })
    message_chunk("replayed history one")
    message_chunk("replayed history two")


def handle_ask(prompt_id):
    send({
        "jsonrpc": "2.0",
        "id": PERMISSION_REQUEST_ID,
        "method": "session/request_permission",
        "params": {
            "sessionId": active_session_id,
            "toolCall": {"toolCallId": "call_ask", "title": "Delete file"},
            "options": [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject once", "kind": "reject_once"},
            ],
        },
    })
    while True:
        line = sys.stdin.readline()
        if not line:
            return
        message = json.loads(line)
        if message.get("id") == PERMISSION_REQUEST_ID and (
            "result" in message or "error" in message
        ):
            outcome = message.get("result", {}).get("outcome", {})
            if outcome.get("outcome") == "selected":
                chosen = outcome.get("optionId", "unknown")
            else:
                chosen = outcome.get("outcome", "cancelled")
            message_chunk("chosen: " + chosen)
            respond(prompt_id, {"stopReason": "end_turn"})
            return


def handle_prompt(prompt_id, text):
    conversation = conversations.setdefault(
        active_session_id,
        {"cwd": os.getcwd(), "prompts": 0},
    )
    conversation["prompts"] = int(conversation.get("prompts", 0)) + 1
    save_conversations()
    prompts = conversation["prompts"]
    if text == "hello":
        message_chunk("hello ")
        message_chunk("world")
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "count":
        message_chunk(f"prompts: {prompts}")
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "think":
        thought_chunk("thinking...")
        message_chunk("the ")
        message_chunk("answer")
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "tool":
        notify({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1",
            "title": "Run command",
            "kind": "execute",
            "status": "pending",
        })
        notify({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_1",
            "status": "completed",
            "content": [{
                "type": "content",
                "content": {"type": "text", "text": "tool output"},
            }],
        })
        message_chunk("done")
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "write":
        notify({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_write",
            "name": "write",
            "title": "write",
            "kind": "edit",
            "status": "pending",
            "locations": [],
            "rawInput": {},
        })
        notify({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_write",
            "status": "in_progress",
            "kind": "edit",
            "title": "write",
            "locations": [{"path": "/tmp/notes.txt"}],
            "rawInput": {"path": "notes.txt", "content": "alpha\nBETA\ngamma\ndelta\n"},
        })
        notify({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_write",
            "status": "completed",
            "locations": [{"path": "/tmp/notes.txt"}],
            "content": [
                {
                    "type": "content",
                    "content": {"type": "text", "text": "Edited notes.txt"},
                },
                {
                    "type": "diff",
                    "path": "/tmp/notes.txt",
                    "oldText": "alpha\nbeta\ngamma\ndelta\n",
                    "newText": "alpha\nBETA\ngamma\ndelta\n",
                },
            ],
        })
        message_chunk("done")
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "plan":
        notify({
            "sessionUpdate": "plan",
            "entries": [
                {"content": "step one", "priority": "high", "status": "pending"},
                {"content": "step two", "priority": "medium", "status": "in_progress"},
            ],
        })
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "ask":
        handle_ask(prompt_id)
    elif text == "slow":
        while True:
            line = sys.stdin.readline()
            if not line:
                return
            message = json.loads(line)
            if (
                message.get("method") == "session/cancel"
                and message.get("params", {}).get("sessionId") == active_session_id
            ):
                respond(prompt_id, {"stopReason": "cancelled"})
                return
    elif text == "crash":
        sys.exit(1)
    elif text == "boom":
        error(prompt_id, -32000, "boom")
    elif text == "empty":
        respond(prompt_id, {"stopReason": "end_turn"})
    elif text == "refusal":
        respond(prompt_id, {"stopReason": "refusal"})
    elif text == "broke":
        error(prompt_id, -32603, "Internal error: budget exhausted")
    else:
        respond(prompt_id, {"stopReason": "end_turn"})


def dump_environment():
    directory = os.environ.get("SF_FAKE_AGENT_DUMP_DIR")
    if not directory:
        return
    path = os.path.join(directory, f"{os.getpid()}.json")
    with open(path, "w") as handle:
        json.dump({
            "OPENCODE_CONFIG_CONTENT": os.environ.get("OPENCODE_CONFIG_CONTENT", ""),
        }, handle)


def handle_resume(request_id, method, params):
    global active_session_id
    session_id = params.get("sessionId")
    cwd = params.get("cwd")
    if not isinstance(session_id, str) or session_id not in conversations:
        error(request_id, -32002, f"session not found: {session_id}")
        return
    stored = conversations[session_id]
    if stored.get("cwd") != cwd:
        error(request_id, -32602, f"cwd mismatch: {cwd} is not {stored.get('cwd')}")
        return
    stored["last_resume"] = {
        "method": method,
        "sessionId": session_id,
        "cwd": cwd,
    }
    active_session_id = session_id
    if method == "session/load":
        replay_updates()
    save_conversations()
    respond(request_id, {"configOptions": config_options()})


def main():
    global current_model, active_session_id, conversations
    global ready_failures_remaining, server_unavailable
    conversations = load_conversations()
    ready_failures_remaining = int(
        os.environ.get("SF_FAKE_AGENT_READY_FAILURES", "0") or "0"
    )
    server_unavailable = os.environ.get("SF_FAKE_AGENT_SERVER_UNAVAILABLE") == "1"
    dump_environment()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        method = message.get("method")
        request_id = message.get("id")
        params = message.get("params") or {}

        if method == "initialize":
            respond(request_id, {
                "protocolVersion": 1,
                "agentCapabilities": agent_capabilities(),
                "agentInfo": {"name": "fake-agent", "version": "0.1.0"},
            })
        elif method == "session/new":
            active_session_id = SESSION_ID
            conversations[SESSION_ID] = {
                "cwd": params.get("cwd", ""),
                "prompts": 0,
            }
            save_conversations()
            respond(request_id, {
                "sessionId": SESSION_ID,
                "configOptions": config_options(),
            })
        elif method == "session/resume" or method == "session/load":
            handle_resume(request_id, method, params)
        elif method == "session/set_config_option":
            current_model = params.get("value", current_model)
            respond(request_id, {"configOptions": config_options()})
        elif method == "session/list":
            if ready_failures_remaining != 0:
                if ready_failures_remaining > 0:
                    ready_failures_remaining -= 1
                log_ready("unavailable")
                error(
                    request_id,
                    -32603,
                    "Internal error: OpenCode server is unavailable",
                )
            else:
                log_ready("ok")
                respond(request_id, {"sessions": []})
        elif method == "session/prompt":
            if server_unavailable:
                error(
                    request_id,
                    -32603,
                    "Internal error: OpenCode server is unavailable",
                )
            else:
                handle_prompt(request_id, prompt_text(params))
        elif method == "session/cancel":
            pass
        elif request_id is not None:
            error(request_id, -32601, "method not found")


if __name__ == "__main__":
    main()
