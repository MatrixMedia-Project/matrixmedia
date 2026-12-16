# shellcheck shell=bash
# mmctl fakestripe-seed: adopt mm-core's demo subscriptions into the fake Stripe.
#
# Reads mm_subscriptions rows whose id is a fake one (sub_fake...) and POSTs each to the
# fake-only /_mm/seed_subscription. Safe to rerun (a 409 means already adopted) and sends no
# webhooks. No `renew` key is sent, so the fake freezes rows whose period has already lapsed
# (it defaults renew to current_period_end > now). The fake is internal-only: it is reached
# through `docker exec` inside its own container, never a published port.
: "${MM_PG_APP_CONTAINER:=matrixmedia-mm-postgres-1}" "${MM_PG_APP_DB:=matrixmedia}" "${MM_FAKESTRIPE_CONTAINER:=matrixmedia-mm-fakestripe-1}"

# One column per row: "<stripe_subscription_id> <json>".
fakestripe_seed_sql() {
  cat <<'SQL'
SELECT s.stripe_subscription_id || ' ' || json_build_object(
  'id', s.stripe_subscription_id,
  'customer', 'cus_fake' || substr(md5(s.subscriber_user_id), 1, 16),
  'price', COALESCE(t.stripe_price_id, 'price_unset'),
  'status', CASE s.status WHEN 'cancelled' THEN 'canceled' ELSE s.status END,
  'current_period_end', extract(epoch FROM s.current_period_end)::bigint,
  'cancel_at_period_end', s.cancel_at_period_end,
  'canceled_at', extract(epoch FROM s.cancelled_at)::bigint,
  'metadata', json_build_object(
    'subscription_id', s.id,
    'subscriber_user_id', s.subscriber_user_id,
    'creator_user_id', s.creator_user_id,
    'tier_id', s.tier_id)
)::text
FROM mm_subscriptions s
JOIN mm_subscription_tiers t ON t.id = s.tier_id
WHERE s.stripe_subscription_id LIKE 'sub\_fake%'
  AND s.status IN ('active', 'past_due', 'incomplete', 'cancelled')
ORDER BY s.created_at;
SQL
}

fakestripe_seed() {
  local rows id body code seeded=0 existing=0 failed=0
  rows="$(fakestripe_seed_sql | docker exec -i "$MM_PG_APP_CONTAINER" \
    sh -c 'psql -U "$POSTGRES_USER" -d "$1" -At -v ON_ERROR_STOP=1' sh "$MM_PG_APP_DB")" \
    || { echo "fakestripe-seed: reading mm_subscriptions failed" >&2; return 1; }
  while IFS=' ' read -r id body; do
    [ -n "$id" ] || continue
    code="$(docker exec -i "$MM_FAKESTRIPE_CONTAINER" curl -s -o /dev/null -w '%{http_code}' \
      -X POST -H 'Content-Type: application/json' --data-binary @- \
      http://127.0.0.1:8787/_mm/seed_subscription <<<"$body")" || code=000
    echo "$id $code"
    case "$code" in
      201) seeded=$((seeded + 1)) ;;
      409) existing=$((existing + 1)) ;;
      *)   failed=$((failed + 1)) ;;
    esac
  done <<<"$rows"
  echo "seeded=$seeded existing=$existing failed=$failed"
  [ "$failed" -eq 0 ]
}
