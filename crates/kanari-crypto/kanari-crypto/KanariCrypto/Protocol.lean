import KanariCrypto.Dispatch

namespace KanariCrypto

/-- Abstract primitive correctness assumptions (not proved here). -/
structure PrimitiveAssumptions where
  classicalSigCorrect : Prop
  pqSigCorrect : Prop
  hybridSigCorrect : Prop
  zkLoginProofCorrect : Prop

/-- Protocol-level acceptance model: route selected and required primitive assumption holds. -/
def acceptedByRoute (a : PrimitiveAssumptions) : VerifyRoute -> Prop
  | .classicalEcdsaOrEd25519 => a.classicalSigCorrect
  | .hybrid => a.hybridSigCorrect
  | .purePqc => a.pqSigCorrect
  | .zkLoginBundle => a.zkLoginProofCorrect

def curveAccepted (a : PrimitiveAssumptions) (policy : CryptoPolicy) (c : CurveType) : Prop :=
  policy.allowsCurve c = true ∧ acceptedByRoute a c.verifyRoute

theorem pq_policy_needs_no_classical_primitive
    (a : PrimitiveAssumptions) (c : CurveType)
    (h : curveAccepted a .hybridOrPqOnly c) :
    c.isClassical = false := by
  rcases h with ⟨hallow, _⟩
  exact hybridOrPqOnly_rejects_classical c hallow

theorem pqOnly_no_hybrid_route
    (a : PrimitiveAssumptions) (c : CurveType)
    (h : curveAccepted a .pqOnly c) :
    c.isHybrid = false := by
  rcases h with ⟨hallow, _⟩
  simp [CryptoPolicy.allowsCurve] at hallow
  cases hhy : c.isHybrid <;> simp [hhy] at hallow ⊢

theorem pqOnly_accepted_implies_pq_route_or_zkImpossible
    (a : PrimitiveAssumptions) (c : CurveType)
    (h : curveAccepted a .pqOnly c) :
    c.verifyRoute = .purePqc := by
  rcases h with ⟨hallow, _⟩
  cases c <;> simp [CryptoPolicy.allowsCurve, CurveType.verifyRoute, CurveType.isPostQuantum, CurveType.isHybrid] at hallow ⊢

end KanariCrypto