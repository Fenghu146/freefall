"""A stream can have valid events and still give the planner no text (#832)."""

import asyncio

import httpx
import pytest

from freefall.config import Config, load_config
from freefall.providers import _http
from freefall.providers.openai_compatible import OpenAICompatibleProvider
from test_brain import make

ROLE = 'data: {"choices":[{"delta":{"role":"assistant"}}]}\n\n'
BLANK = 'data: {"choices":[{"delta":{"content":" \\t\\n"}}]}\n\n'
COMMAND = 'data: {"choices":[{"delta":{"content":"done \\"ready\\""}}]}\n\n'
USAGE = 'data: {"choices":[],"usage":{"prompt_tokens":7}}\n\n'
EMPTY_AT_LIMIT = 'data: {"choices":[{"delta":{},"finish_reason":"length"}]}\n\n'
END = "data: [DONE]\n\n"


def test_minimax_planner_budget_respects_explicit_limits_and_provider_switches(monkeypatch, tmp_path):
    route = "openai-compatible:minimax-code/MiniMax-M3.1-Flash"
    cfg = Config(provider=route)
    assert cfg.planner_tokens() == 3072
    assert cfg.planner_tokens("openai-compatible:other") == 600
    assert Config(provider="fake:demo").planner_tokens(route) == 3072
    assert Config(provider=route, max_tokens=900).planner_tokens() == 900
    path = tmp_path / "config.toml"
    path.write_text(f'provider = "{route}"\nmax_tokens = 600\n')
    monkeypatch.delenv("FREEFALL_MAX_TOKENS", raising=False)
    monkeypatch.delenv("FREEFALL_PROVIDER", raising=False)
    assert load_config(path).planner_tokens() == 600
    monkeypatch.setenv("FREEFALL_MAX_TOKENS", "1024")
    assert load_config(path).planner_tokens() == 1024


def test_reasoning_is_never_executed_as_a_command(monkeypatch):
    reasoning = 'data: {"choices":[{"delta":{"reasoning_content":"click 100 100"}}]}\n\n'
    result = plan(monkeypatch, reasoning + EMPTY_AT_LIMIT + END)
    assert result.status == "error" and result.commands == 0
    result = plan(monkeypatch, reasoning + COMMAND + END)
    assert result.status == "done" and result.commands == 1 and result.summary == "ready"


def test_minimax_direct_reply_only_applies_to_that_route_without_an_effort_override():
    model = "minimax-code/MiniMax-M3.1-Flash"
    provider = OpenAICompatibleProvider(model, None, "https://example.invalid")
    payload = provider.payload([], [], 3072)
    assert payload["reasoning_effort"] == "none" and payload["thinking"] == {"type": "disabled"}
    provider = OpenAICompatibleProvider(model, None, "https://example.invalid", reasoning_effort="high")
    payload = provider.payload([], [], 3072)
    assert payload["reasoning_effort"] == "high" and "thinking" not in payload
    other = OpenAICompatibleProvider("another-model", None, "https://example.invalid").payload([], [], 600)
    assert "reasoning_effort" not in other and "thinking" not in other


def plan(monkeypatch, body, *, stop=False):
    brain, _, backend, _ = make("", verify_done=False)
    brain.provider = OpenAICompatibleProvider("test", None, "https://example.invalid")
    requests = []

    def reply(request):
        requests.append(request)
        if stop:
            brain.killswitch.trigger("user stop")
        return httpx.Response(200, text=body, headers={"content-type": "text/event-stream"})

    async def run():
        async with httpx.AsyncClient(transport=httpx.MockTransport(reply)) as client:
            monkeypatch.setattr(_http, "client", lambda base_url: client)
            return await brain.run("read the label")

    result = asyncio.run(run())
    assert len(requests) == 1
    assert not backend.posted
    return result


@pytest.mark.parametrize("body", [END, USAGE, ROLE + END, BLANK + BLANK + END, EMPTY_AT_LIMIT])
def test_empty_plan_stops_without_sending_the_screen_again(monkeypatch, body):
    result = plan(monkeypatch, body)
    assert result.status == "error" and result.failed_model == "openai-compatible:test"
    assert result.error == "the planner returned no text"
    assert result.commands == 0


def test_text_can_follow_a_role_and_whitespace_and_end_with_usage(monkeypatch):
    result = plan(monkeypatch, ROLE + BLANK + COMMAND + USAGE + END)
    assert result.status == "done" and result.commands == 1 and result.summary == "ready"


def test_stopping_before_the_first_token_is_not_a_model_failure(monkeypatch):
    result = plan(monkeypatch, END, stop=True)
    assert result.status == "stopped" and result.summary == "user stop"
    assert not result.failed_model
