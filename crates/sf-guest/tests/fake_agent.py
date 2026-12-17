#!/usr/bin/env python3
"""Fake ACP agent used by the guest tests. Standard library only."""

import json
import os
import sys

SESSION_ID = "ses_fake"
PERMISSION_REQUEST_ID = 1001
current_model = "default"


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
        "params": {"sessionId": SESSION_ID, "update": update},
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


def handle_ask(prompt_id):
    send({
        "jsonrpc": "2.0",
        "id": PERMISSION_REQUEST_ID,
        "method": "session/request_permission",
        "params": {
            "sessionId": SESSION_ID,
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
    if text == "hello":
        message_chunk("hello ")
        message_chunk("world")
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
                and message.get("params", {}).get("sessionId") == SESSION_ID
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


def main():
    global current_model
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
                "agentCapabilities": {},
                "agentInfo": {"name": "fake-agent", "version": "0.1.0"},
            })
        elif method == "session/new":
            respond(request_id, {
                "sessionId": SESSION_ID,
                "configOptions": config_options(),
            })
        elif method == "session/set_config_option":
            current_model = params.get("value", current_model)
            respond(request_id, {"configOptions": config_options()})
        elif method == "session/prompt":
            handle_prompt(request_id, prompt_text(params))
        elif method == "session/cancel":
            pass
        elif request_id is not None:
            error(request_id, -32601, "method not found")


if __name__ == "__main__":
    main()
