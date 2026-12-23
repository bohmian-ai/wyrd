"""Policy citation & hallucination benchmark (Control A / Control B / Wyrd).

Compares raw single-shot API calls, multi-turn tool-calling agents without
server-side citation enforcement, and Wyrd direct Agent checks with
``citations_required=True`` on a contamination-free synthetic regulated policy
corpus with 100% deterministic grading (zero LLM-as-judge).
"""
