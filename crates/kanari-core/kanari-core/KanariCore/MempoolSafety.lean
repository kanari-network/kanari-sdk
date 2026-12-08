import KanariCore.Mempool

namespace KanariCore.Mempool

-- Empty mempool satisfies the invariant.
theorem emptyMempool_inv : MempoolInv emptyMempool := by
  unfold MempoolInv emptyMempool mempoolSize senderDepth primaryDepth congestionDepth
  simp

-- Admitting a tx keeps hash set growing by exactly one.
theorem admit_increases_size (m : Mempool) (tx : PendingTx) :
    mempoolSize (admit m tx) = mempoolSize m + 1 := by
  unfold admit mempoolSize
  simp [List.length_append]

-- Admitting a tx keeps byte count additive.
theorem admit_increases_bytes (m : Mempool) (tx : PendingTx) :
    (admit m tx).pendingBytes = m.pendingBytes + tx.sizeBytes := by
  unfold admit
  rfl

-- Admissibility implies hash not already pending.
theorem admissible_hash_not_pending (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) : ¬ hashAlreadyPending m tx.hash := by
  exact hadm.1

-- Admissibility implies sender cap ok.
theorem admissible_sender_cap (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) : senderCapOk m tx.sender := by
  exact hadm.2.1

-- Admissibility implies primary lane cap ok.
theorem admissible_primary_cap (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) : primaryLaneCapOk m tx.primaryAccess := by
  exact hadm.2.2.1

-- Admissibility implies congestion lane cap ok.
theorem admissible_congestion_cap (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) : congestionLaneCapOk m tx.congestionAccess := by
  exact hadm.2.2.2.1

-- Admissibility implies size cap ok.
theorem admissible_size_cap (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) : sizeCapOk m 1 := by
  exact hadm.2.2.2.2.1

-- Admissibility implies byte cap ok.
theorem admissible_byte_cap (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) : byteCapOk m tx.sizeBytes := by
  exact hadm.2.2.2.2.2

-- Admitting preserves the size/hash-length invariant.
theorem admit_preserves_size_inv (m : Mempool) (tx : PendingTx) (hinv : m.txs.length = m.txHashes.length) :
    (admit m tx).txs.length = (admit m tx).txHashes.length := by
  unfold admit
  simp [List.length_append]
  exact hinv


-- Safety bounds after admission (single-tx admission model).
theorem admit_sender_count_le_max (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) :
    (admit m tx).senderCounts tx.sender <= MAX_PENDING_PER_SENDER := by
  have hcap := admissible_sender_cap m tx hadm
  unfold senderCapOk senderDepth at hcap
  unfold admit
  simp
  exact Nat.succ_le_of_lt hcap

theorem admit_primary_count_le_max (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) :
    (admit m tx).primaryCounts tx.primaryAccess <= MAX_PENDING_PER_LANE := by
  have hcap := admissible_primary_cap m tx hadm
  unfold primaryLaneCapOk primaryDepth at hcap
  unfold admit
  simp
  exact Nat.succ_le_of_lt hcap

theorem admit_congestion_count_le_max (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) :
    (admit m tx).congestionCounts tx.congestionAccess <= MAX_PENDING_PER_LANE := by
  have hcap := admissible_congestion_cap m tx hadm
  unfold congestionLaneCapOk congestionDepth at hcap
  unfold admit
  simp
  exact Nat.succ_le_of_lt hcap

theorem admit_size_le_max (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) :
    mempoolSize (admit m tx) <= MAX_MEMPOOL_SIZE := by
  have hcap := admissible_size_cap m tx hadm
  unfold sizeCapOk mempoolSize at hcap
  unfold admit
  simp [mempoolSize, List.length_append]
  exact hcap

theorem admit_bytes_le_max (m : Mempool) (tx : PendingTx)
    (hadm : Admissible m tx) :
    (admit m tx).pendingBytes <= MAX_MEMPOOL_BYTES := by
  have hcap := admissible_byte_cap m tx hadm
  unfold byteCapOk mempoolBytes at hcap
  unfold admit
  exact hcap

end KanariCore.Mempool