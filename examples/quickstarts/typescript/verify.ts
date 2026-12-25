import { WyrdState } from "wyrd-ai";

// 1. Run the Verifier
const state = await WyrdState.declare("support-reply.yaml");
const result = await state.run().observe.verify("no-refund-promise", {
  answer: "You have a guaranteed refund.",
});
console.log(result.outcome.verdict, result.execution_id);
