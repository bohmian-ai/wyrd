from wyrd import WyrdState
from wyrd.verify import Check, ComparisonOperator, Requirement, Service, Verifier

# 1. Create a Verifier
rule = Verifier(
    "refund-check",
    inputs={"answer": str},
    requirements=[
        Requirement(
            "no-promise",
            "Never guarantee a refund.",
            Check.assert_("inputs.answer", ComparisonOperator.NotContains, "guaranteed refund"),
        )
    ],
)
service = Service("reply-demo", verified_by=[rule])

# 2. Run the Verifier
state = WyrdState.declare(service)
with state.run() as run:
    result = run.observe.verify("refund-check", answer="You have a guaranteed refund.")
    print(result.verdict, result.execution_id)
