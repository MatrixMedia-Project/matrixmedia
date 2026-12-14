import { useState } from "react";
import {
  connectStripe,
  type ChargeMode,
  type CreatorStripeStatus,
} from "../api/CreatorApiClient";

/**
 * Creator Studio "Payments" card: how the creator's Stripe account is
 * connected, whether Stripe Tax applies at checkout, and the button to
 * connect (or move to the direct mode this server now uses).
 */
export function StripeConnectCard({
  stripe,
  serverMode,
}: {
  stripe: CreatorStripeStatus;
  serverMode: ChargeMode;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const canReconnect =
    stripe.connected &&
    stripe.mode === "destination" &&
    serverMode === "direct";
  const canConnect = !stripe.connected;

  async function start(reconnect: boolean) {
    setBusy(true);
    setError("");
    try {
      const { onboarding_url } = await connectStripe(reconnect);
      window.open(onboarding_url, "_blank", "noopener,noreferrer");
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not start Stripe setup");
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="card mm-stripe-card">
      <h3>Payments</h3>

      {stripe.connected && stripe.mode === "direct" && (
        <div>Payments go straight to your Stripe account.</div>
      )}
      {stripe.connected && stripe.mode === "destination" && (
        <div>Payments pass through this server&apos;s Stripe account.</div>
      )}

      {stripe.reconnect_pending && (
        <div>Finish setting up your new Stripe account to switch over.</div>
      )}

      {stripe.connected && stripe.mode === "direct" && (
        <div>
          {stripe.tax_collection_active
            ? "Tax at checkout: on (from your Stripe Tax settings)"
            : "Tax at checkout: off"}
        </div>
      )}

      {(canReconnect || canConnect) && (
        <div>
          <button
            type="button"
            className="btn btn-primary"
            disabled={busy}
            onClick={() => void start(canReconnect)}
          >
            {canReconnect ? "Reconnect Stripe" : "Connect Stripe"}
          </button>
        </div>
      )}

      {error && <div className="mm-stripe-card-error">{error}</div>}

      {stripe.connected && (
        <div className="mm-stripe-card-note">
          If you disconnect MatrixMedia in your Stripe dashboard, new tips and
          subscriptions stop at once. Your subscribers keep access until their
          paid period ends, and Stripe keeps billing them on your account until
          they cancel.
        </div>
      )}
    </div>
  );
}
