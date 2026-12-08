import { useState } from 'react';
import { useWallet } from '@solana/wallet-adapter-react';
import { usePositions } from '../hooks/usePositions';
import { useTrading } from '../hooks/useTrading';

export function CollateralPanel() {
  const { connected } = useWallet();
  const { userAccount, refreshAccount } = usePositions();
  const {
    depositCollateral,
    withdrawCollateral,
    isLoading,
    error,
    clearError,
    lastTxSignature,
    getExplorerUrl,
  } = useTrading();

  const [amount, setAmount] = useState('');
  const [mode, setMode] = useState<'deposit' | 'withdraw'>('deposit');
  const [successMessage, setSuccessMessage] = useState<string | null>(null);

  if (!connected) {
    return (
      <div className="collateral-panel">
        <p className="connect-message">Connect wallet to manage collateral</p>
      </div>
    );
  }

  const handleSubmit = async () => {
    if (!amount || parseFloat(amount) <= 0) return;

    clearError();
    setSuccessMessage(null);

    try {
      if (mode === 'deposit') {
        await depositCollateral(parseFloat(amount));
        setSuccessMessage('Deposit successful!');
      } else {
        await withdrawCollateral(parseFloat(amount));
        setSuccessMessage('Withdrawal successful!');
      }

      setAmount('');

      // Refresh account balance
      if (refreshAccount) {
        await refreshAccount();
      }

      setTimeout(() => setSuccessMessage(null), 10000);
    } catch (err) {
      console.error('Collateral operation failed:', err);
    }
  };

  // Free balance; what pending orders reserved is held apart until their outcome (D57)
  const balance = userAccount?.collateralBalance ?? 0;
  const reserved = userAccount?.reservedCollateral ?? 0;

  return (
    <div className="collateral-panel">
      <h3>Collateral</h3>

      <div className="balance-display">
        <span className="label">Available Balance</span>
        <span className="value">${balance.toFixed(2)} USDC</span>
      </div>
      {reserved > 0 && (
        <div className="balance-display" title="Held by your pending orders until their outcome; what a fill does not use comes back here">
          <span className="label">Reserved in pending orders</span>
          <span className="value">${reserved.toFixed(2)} USDC</span>
        </div>
      )}

      <div className="mode-tabs">
        <button
          className={`mode-tab ${mode === 'deposit' ? 'active' : ''}`}
          onClick={() => setMode('deposit')}
        >
          Deposit
        </button>
        <button
          className={`mode-tab ${mode === 'withdraw' ? 'active' : ''}`}
          onClick={() => setMode('withdraw')}
        >
          Withdraw
        </button>
      </div>

      <div className="form-group">
        <label>Amount (USDC)</label>
        <div className="input-with-max">
          <input
            type="number"
            value={amount}
            onChange={(e) => setAmount(e.target.value)}
            placeholder="0.00"
            min="0"
            step="0.01"
          />
          {mode === 'withdraw' && balance > 0 && (
            <button
              className="max-btn"
              onClick={() => setAmount(balance.toString())}
              type="button"
            >
              Max
            </button>
          )}
        </div>
      </div>

      {mode === 'deposit' && (
        <p className="info-text">
          Deposit USDC to use as margin for trading positions.
        </p>
      )}

      {mode === 'withdraw' && (
        <p className="info-text">
          Withdraw available USDC from your account. Collateral locked in open positions or reserved by pending orders cannot be
          withdrawn. Close payouts, LP claims and returned reserves are credited here.
        </p>
      )}

      {/* Error message */}
      {error && (
        <div className="error-message" onClick={clearError}>
          {error}
        </div>
      )}

      {/* Success message */}
      {successMessage && lastTxSignature && (
        <div className="success-message">
          {successMessage}{' '}
          <a
            href={getExplorerUrl(lastTxSignature)}
            target="_blank"
            rel="noopener noreferrer"
          >
            View tx
          </a>
        </div>
      )}

      <button
        className="submit-btn"
        onClick={handleSubmit}
        disabled={
          !amount ||
          parseFloat(amount) <= 0 ||
          isLoading ||
          (mode === 'withdraw' && parseFloat(amount) > balance)
        }
      >
        {isLoading
          ? 'Processing...'
          : mode === 'deposit'
          ? 'Deposit USDC'
          : 'Withdraw USDC'}
      </button>
    </div>
  );
}
