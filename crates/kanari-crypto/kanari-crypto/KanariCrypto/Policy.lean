import KanariCrypto.Curves

namespace KanariCrypto

/-- Policy for algorithm acceptance. Model only. -/
inductive CryptoPolicy where
  | classicalAllowed
  | hybridOrPqOnly
  | pqOnly
deriving DecidableEq, Repr

def CryptoPolicy.allowsCurve : CryptoPolicy -> CurveType -> Bool
  | .classicalAllowed, _ => true
  | .hybridOrPqOnly, c => c.isPostQuantum
  | .pqOnly, c => c.isPostQuantum && !c.isHybrid

def CryptoPolicy.requiresQuantumResistance : CryptoPolicy -> Bool
  | .classicalAllowed => false
  | .hybridOrPqOnly => true
  | .pqOnly => true

theorem pqOnly_implies_post_quantum (p : CryptoPolicy) (c : CurveType) :
    p = .pqOnly -> p.allowsCurve c = true -> c.isPostQuantum = true := by
  intro hp hallow
  subst hp
  simp [CryptoPolicy.allowsCurve] at hallow
  exact hallow.1

theorem pqOnly_rejects_hybrid (p : CryptoPolicy) (c : CurveType) :
    p = .pqOnly -> c.isHybrid = true -> p.allowsCurve c = false := by
  intro hp hhy
  subst hp
  simp [CryptoPolicy.allowsCurve, hhy]

theorem pqOnly_rejects_classical (c : CurveType) :
    CryptoPolicy.pqOnly.allowsCurve c = true -> c.isClassical = false := by
  intro h
  have hpq : c.isPostQuantum = true := by
    simp [CryptoPolicy.allowsCurve] at h
    exact h.1
  exact post_quantum_not_classical c hpq

theorem hybridOrPqOnly_rejects_classical (c : CurveType) :
    CryptoPolicy.hybridOrPqOnly.allowsCurve c = true -> c.isClassical = false := by
  intro h
  simp [CryptoPolicy.allowsCurve] at h
  exact post_quantum_not_classical c h

theorem hybridOrPqOnly_allows_hybrid (c : CurveType) :
    c.isHybrid = true -> CryptoPolicy.hybridOrPqOnly.allowsCurve c = true := by
  intro h
  simp [CryptoPolicy.allowsCurve, hybrid_implies_post_quantum c h]

theorem pqOnly_allows_pure_pq (c : CurveType) :
    c.isPostQuantum = true -> c.isHybrid = false -> CryptoPolicy.pqOnly.allowsCurve c = true := by
  intro hpq hhy
  simp [CryptoPolicy.allowsCurve, hpq, hhy]

theorem classicalAllowed_allows_all (c : CurveType) :
    CryptoPolicy.classicalAllowed.allowsCurve c = true := by
  rfl

theorem quantum_resistant_policy_rejects_k256 :
    CryptoPolicy.hybridOrPqOnly.allowsCurve .K256 = false := by rfl

theorem quantum_resistant_policy_rejects_p256 :
    CryptoPolicy.hybridOrPqOnly.allowsCurve .P256 = false := by rfl

theorem quantum_resistant_policy_rejects_ed25519 :
    CryptoPolicy.hybridOrPqOnly.allowsCurve .Ed25519 = false := by rfl

theorem pqOnly_accepts_dilithium3 :
    CryptoPolicy.pqOnly.allowsCurve .Dilithium3 = true := by rfl

theorem pqOnly_accepts_sphincs :
    CryptoPolicy.pqOnly.allowsCurve .SphincsPlusSha256Robust = true := by rfl

theorem pqOnly_rejects_ed25519_dilithium3_hybrid :
    CryptoPolicy.pqOnly.allowsCurve .Ed25519Dilithium3 = false := by rfl

end KanariCrypto