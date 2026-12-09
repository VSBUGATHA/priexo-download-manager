import qrCodeImg from "../../assets/qr.png";
import { Modal } from "../../components/Modal";
import { openUrl } from "../../lib/links";

export const PAYPAL_ME_URL = "https://www.paypal.me/bvsnarayana";

export function SupportDialog({ open, onClose }: { open: boolean; onClose: () => void }) {
  return (
    <Modal
      open={open}
      onClose={onClose}
      width={430}
      title="Support Priexo Download Manager ♥"
      icon={
        <span className="coffee-modal-icon" aria-hidden="true">
          &#9749;
        </span>
      }
      initialFocus="[data-autofocus]"
    >
      <div className="support-modal">
        <p className="support-modal__desc">
          Priexo Download Manager is 100% free &amp; open source. If it helps your downloads, consider supporting development.
        </p>

        <button
          type="button"
          className="paypal-cta"
          data-autofocus
          onClick={() => void openUrl(PAYPAL_ME_URL)}
        >
          Pay with PayPal
        </button>

        <button
          type="button"
          className="paypal-url"
          onClick={() => void openUrl(PAYPAL_ME_URL)}
        >
          {PAYPAL_ME_URL}
        </button>

        <div className="or-divider">OR</div>

        <div className="qr-box">
          <img src={qrCodeImg} alt="UPI QR code — Scan to pay with any UPI app" />
        </div>
        <p className="qr-hint">Scan with any UPI app</p>
      </div>
    </Modal>
  );
}
