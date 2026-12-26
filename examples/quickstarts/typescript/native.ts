import { verify, WyrdState } from "wyrd-ai";

const { Check, Requirement, Service, Verifier } = verify;

// 1. Create a Verifier
const rule = new Verifier("refund-check", {
  inputs: { answer: { type: "string" } },
  requirements: [
    new Requirement(
      "no-promise",
      "Never guarantee a refund.",
      Check.assert("inputs.answer", "not_contains", "guaranteed refund"),
    ),
  ],
});
const service = new Service("reply-demo", { verified_by: [rule] });

// 2. Run the Verifier
const state = await WyrdState.declare(service);
const result = await state.run().observe.verify("refund-check", {
  answer: "You have a guaranteed refund.",
});
console.log(result.outcome.verdict, result.execution_id);
