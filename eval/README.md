# Eval harness

Fixed questions (`cases.json`) measure whether an LLM picks the right MCP
tool and gets the right answer from the demo dataset.

```bash
docker compose -f docker-compose.demo.yml up --build   # demo data on :4000
python3 eval/run_eval.py --list-tools                  # smoke test
LLM_API_KEY=... LLM_MODEL=gpt-4o-mini python3 eval/run_eval.py --run
# -> eval/report.json with per-case results and success rate (exit 1 below 80%)
```

Any OpenAI-compatible endpoint works via `LLM_BASE_URL`. Add cases as
`{id, question, expected_tools, answer_contains?}`.
