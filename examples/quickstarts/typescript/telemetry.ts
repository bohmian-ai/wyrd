import { trace } from "@opentelemetry/api";
import { verify, WyrdState } from "wyrd-ai";

// 1. Start telemetry and send a span
const state = await WyrdState.declare(new verify.Service("hello-wyrd"));
await state.configure();

const span = trace.getTracer("demo").startSpan("hello");
console.log("Hello, Wyrd!");
span.end();

await state.shutdown();
