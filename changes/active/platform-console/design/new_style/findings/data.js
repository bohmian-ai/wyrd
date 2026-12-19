// Fictional retained report for comparing navigation. Path, line, severity,
// title, explanation, original source line, suggested replacement.
const reportData=[
 ['src/api/refunds.py',48,'High','Refund ID missing from response','Existing clients use refund_id to reconcile a completed refund with the original order. Changing the key to id breaks that lookup.','        "id": refund.id,','        "refund_id": refund.id,'],
 ['src/api/refunds.py',49,'Medium','Amount changes units','The documented unit is cents. Returning a decimal amount silently changes client totals.','        "amount": refund.amount,','        "amount": refund.amount_cents,'],
 ['src/api/refunds.py',61,'Low','Keep the currency code uppercase','Callers compare this value to uppercase ISO currency codes.','        "currency": refund.currency.lower(),','        "currency": refund.currency.upper(),'],
 ['src/api/refunds.py',78,'Medium','Keep the original order reference','The refund identifier and order identifier can differ. The response should link the original order.','        "order_id": refund.id,','        "order_id": refund.order_id,'],
 ['src/api/refunds.py',94,'Low','Empty reason changes type','Use the documented null value when no reason is recorded.','        "reason": refund.reason or "",','        "reason": refund.reason or None,'],
 ['src/api/orders.py',36,'High','Order history loses older refunds','Only the newest refund reaches the response. Existing history views need every refund.','    return refunds[:1]','    return refunds'],
 ['src/api/orders.py',52,'Medium','Missing orders return success','A missing order must preserve the documented 404 response.','    return Response(status=200)','    return Response(status=404)'],
 ['src/api/orders.py',106,'Low','Order date omits timezone','The date loses its UTC offset when converted to a naive value.','    return order.created.date().isoformat()','    return order.created.isoformat()'],
 ['src/clients/payments.py',112,'High','Retry creates a second refund','A new identifier on each retry can duplicate a refund after a response timeout. Preserve the key for this request.','    key = new_key()','    key = request.idempotency_key'],
 ['src/clients/payments.py',144,'Medium','Timeout changes from seconds to ms','The provider accepts a timeout expressed in seconds.','    timeout = config.timeout_ms','    timeout = config.timeout_ms / 1000'],
 ['src/clients/payments.py',173,'Low','Keep the provider reference','The API contract requires the reference returned by the payment provider.','    return result.name','    return result.reference'],
 ['src/schemas/refund.py',18,'High','Nullable amount breaks decoding','Clients require an integer for every completed refund.','    amount: int | None = None','    amount: int'],
 ['src/schemas/refund.py',20,'Medium','Restore the original field alias','Callers still send order_id in the request body.','    order: str','    order: str = Field(alias="order_id")'],
 ['src/schemas/refund.py',32,'Low','Use a stable status value','The documented status is pending while settlement is in progress.','    status: str = "new"','    status: str = "pending"'],
 ['src/events/refunded.py',28,'Medium','Event drops the order ID','A consumer cannot associate the event with the original purchase.','    emit(refund_id=refund.id)','    emit(refund_id=refund.id, order_id=refund.order_id)'],
 ['src/events/refunded.py',50,'Medium','Settlement time omitted','Event readers distinguish settlement from the initial request time.','    return refund.created_at','    return refund.settled_at'],
 ['src/events/refunded.py',67,'Low','Event name changes case','The event topic is case sensitive.','    event = "Refunded"','    event = "refunded"'],
 ['tests/test_refunds.py',42,'Medium','Assert the public response key','This assertion only verifies that a response exists. Protect the public identifier as well.','    assert payload','    assert payload["refund_id"] == refund.id'],
 ['tests/test_refunds.py',59,'Low','Cover the empty reason','A missing reason should still be serialized as null.','    assert response.ok','    assert response.json()["reason"] is None'],
 ['tests/test_refunds.py',86,'Medium','Check partial refund totals','A nonzero amount can still be rounded incorrectly.','    assert amount > 0','    assert amount == 1250'],
 ['tests/test_orders.py',91,'Medium','Check both refund records','An incomplete history currently satisfies this test.','    assert len(rows) > 0','    assert len(rows) == 2'],
 ['tests/test_orders.py',115,'Low','Name the missing order case','The current name obscures the expected 404 behavior.','def test_order() -> None:','def test_missing_order_returns_404() -> None:'],
 ['docs/refunds.md',23,'Medium','Example uses the retired route','The documentation still points to the unversioned refund endpoint.','GET /refunds/{refund_id}','GET /v1/refunds/{refund_id}'],
 ['docs/refunds.md',35,'Low','Describe the amount unit','The example does not explain how monetary values are encoded.','Amount of the refund.','Amount of the refund in cents.']
]
const firstSource=['def serialize(refund: Refund) -> dict:','    return {',reportData[0][5],reportData[1][5],'        "currency": refund.currency,','    }']
