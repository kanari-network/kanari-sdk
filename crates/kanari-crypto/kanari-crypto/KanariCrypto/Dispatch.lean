import KanariCrypto.Curves
import KanariCrypto.Policy

namespace KanariCrypto

/-- Which verification route is used by the Rust dispatcher model. -/
inductive VerifyRoute where
  | classicalEcdsaOrEd25519
  | hybrid
  | purePqc
  | zkLoginBundle
deriving DecidableEq, Repr

def CurveType.verifyRoute : CurveType -> VerifyRoute
  | .K256 | .P256 | .Ed25519 => .classicalEcdsaOrEd25519
  | .K256Dilithium3 | .Ed25519Dilithium3 => .hybrid
  | .Dilithium2 | .Dilithium3 | .Dilithium5 | .SphincsPlusSha256Robust | .Falcon512 | .Falcon1024 => .purePqc
  | .ZkLogin => .zkLoginBundle

inductive SignRoute where
  | normalKey
  | rejectedNoSigningKey
deriving DecidableEq, Repr

def CurveType.signRoute : CurveType -> SignRoute
  | .ZkLogin => .rejectedNoSigningKey
  | _ => .normalKey

def verificationRequiresTaggedAddress : Bool := true

/-- Policy gate before accepting a curve for verification/signing selection. -/
def allowedByQuantumPolicy (policy : CryptoPolicy) (c : CurveType) : Bool :=
  policy.allowsCurve c

theorem zklogin_verify_route : CurveType.ZkLogin.verifyRoute = .zkLoginBundle := by rfl
theorem zklogin_sign_rejected : CurveType.ZkLogin.signRoute = .rejectedNoSigningKey := by rfl

theorem hybrid_route_is_hybrid (c : CurveType) :
    c.verifyRoute = .hybrid -> c.isHybrid = true := by
  cases c <;> simp [CurveType.verifyRoute, CurveType.isHybrid]

theorem pure_pqc_route_implies_post_quantum (c : CurveType) :
    c.verifyRoute = .purePqc -> c.isPostQuantum = true := by
  cases c <;> simp [CurveType.verifyRoute, CurveType.isPostQuantum]

theorem classical_route_implies_classical (c : CurveType) :
    c.verifyRoute = .classicalEcdsaOrEd25519 -> c.isClassical = true := by
  cases c <;> simp [CurveType.verifyRoute, CurveType.isClassical]

theorem quantum_policy_blocks_classical_route (c : CurveType) :
    CryptoPolicy.hybridOrPqOnly.allowsCurve c = true -> c.verifyRoute ≠ .classicalEcdsaOrEd25519 := by
  cases c <;> simp [CryptoPolicy.allowsCurve, CurveType.verifyRoute, CurveType.isPostQuantum]

theorem pqOnly_blocks_hybrid_route (c : CurveType) :
    CryptoPolicy.pqOnly.allowsCurve c = true -> c.verifyRoute ≠ .hybrid := by
  cases c <;> simp [CryptoPolicy.allowsCurve, CurveType.verifyRoute, CurveType.isPostQuantum, CurveType.isHybrid]

theorem sign_route_rejected_iff_zklogin (c : CurveType) :
    c.signRoute = .rejectedNoSigningKey ↔ c = .ZkLogin := by
  cases c <;> simp [CurveType.signRoute]

theorem non_zklogin_sign_route_normal (c : CurveType) (h : c ≠ .ZkLogin) :
    c.signRoute = .normalKey := by
  cases c <;> simp [CurveType.signRoute] at h ⊢

end KanariCrypto