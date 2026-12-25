from wyrd import WyrdState

# 1. Run the Verifier
state = WyrdState.declare("support-reply.yaml")
with state.run() as run:
    result = run.observe.verify("no-refund-promise", answer="You have a guaranteed refund.")
    print(result.verdict, result.execution_id)
