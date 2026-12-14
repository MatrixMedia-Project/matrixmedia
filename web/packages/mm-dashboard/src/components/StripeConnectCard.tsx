import { useState } from "react";
import {
  connectStripe,
  type ChargeMode,
  type CreatorStripeStatus,
} from "../api/CreatorApiClient";

/**
 * Creator Studio "Payments" card: how the creator's Stripe account is
 * connected, whether Stripe has enabled payments on it, whether Stripe Tax
 * applies at checkout, and one button: finish an unfinished Stripe setup,
 * reconnect (move to the direct mode this server now uses), or connect.
 *
 * Stripe's page opens from a link the creator clicks once the onboard call
 * has answered: a window opened after an await is blocked silently by some
 * browsers, and a click on a link never is.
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
  const [onboardingUrl, setOnboardingUrl] = useState("");

  const notEnabled = stripe.connected && !stripe.charges_enabled;
  // A plain onboard links the account already being set up (the pending one
  // first); a reconnect here would replace it with yet another account.
  const canFinish = stripe.reconnect_pending || notEnabled;
  const canReconnect =
    !canFinish &&
    stripe.connected &&
    stripe.mode === "destination" &&
    serverMode === "direct";
  const canConnect = !canFinish && !stripe.connected;

  async function start(reconnect: boolean) {
    setBusy(true);
    setError("");
    try {
      const { onboarding_url } = await connectStripe(reconnect);
      setOnboardingUrl(onboarding_url);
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

      {notEnabled && (
        <div>Stripe hasn&apos;t enabled payments on your account yet.</div>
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

      {onboardingUrl ? (
        <div>
          <a
            className="btn btn-primary"
            href={onboardingUrl}
            target="_blank"
            rel="noopener noreferrer"
          >
            Continue to Stripe
          </a>
        </div>
      ) : (
        (canFinish || canReconnect || canConnect) && (
          <div>
            <button
              type="button"
              className="btn btn-primary"
              disabled={busy}
              onClick={() => void start(canReconnect)}
            >
              {canFinish
                ? "Finish Stripe setup"
                : canReconnect
                  ? "Reconnect Stripe"
                  : "Connect Stripe"}
            </button>
          </div>
        )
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
