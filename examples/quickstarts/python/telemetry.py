from opentelemetry import trace
from wyrd import WyrdState
from wyrd.verify import Service

# 1. Start telemetry and send a span
state = WyrdState.declare(Service("hello-wyrd"))
state.configure()

tracer = trace.get_tracer("demo")
with tracer.start_as_current_span("hello"):
    print("Hello, Wyrd!")

state.shutdown()
