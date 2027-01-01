"""Confirm a leaderboard run's published token counts with the tokenizer itself.

usage: uv run --no-project --with tiktoken python check_tokens.py <documents.json>
"""

import json
import sys

import tiktoken

with open(sys.argv[1], encoding="utf-8") as file:
    documents = json.load(file)
encoding = tiktoken.get_encoding(documents["tokenizer"])
system, history, passages, question = documents["section_tokens"]
for number, asked in enumerate(documents["questions"]):
    counts = [len(encoding.encode(m["content"])) for m in asked["messages"]]
    answer = len(encoding.encode("".join(asked["answer"])))
    expected = [system] + [history // 6] * 6 + [passages + question]
    if counts != expected or answer != documents["answer_tokens"]:
        sys.exit(f"question {number}: counted {counts} and {answer}")
print(f"{len(documents['questions'])} questions hold their published token counts")
