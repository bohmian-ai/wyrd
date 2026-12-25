import time
from uuid import uuid4

from pydantic import BaseModel
from wyrd.bifrost import Bifrost, TableConfig


# 1. Create a table
class Ticket(BaseModel):
    ticket_id: str
    resolved: bool


db = Bifrost(TableConfig(Ticket, "bifrost.datasets.demo_tickets"))
print(db.register())

# 2. Write one row
ticket = Ticket(ticket_id=f"T-{uuid4()}", resolved=True)
db.insert(ticket)
db.flush()

# 3. Read it back
query = "SELECT ticket_id, resolved FROM bifrost.datasets.demo_tickets WHERE ticket_id = $1"
for _ in range(30):
    rows = db.sql(query, [ticket.ticket_id], model=Ticket)
    if rows:
        break
    time.sleep(1)
db.shutdown()
if not rows:
    raise SystemExit(f"{ticket.ticket_id} is not visible yet")
print(rows)
