import KanariCrypto.Curves

namespace KanariCrypto

/-- A tagged address has the form `tag:payload`. -/
structure TaggedAddress where
  curve : CurveType
  payload : String
deriving Repr, DecidableEq

def TaggedAddress.render (a : TaggedAddress) : String :=
  a.curve.tag ++ ":" ++ a.payload

/-- Model of tagged-address parsing for the canonical `tag:payload` shape. -/
def parseCanonicalTaggedAddress? (s : String) : Option TaggedAddress :=
  let parts := s.splitOn ":"
  match parts with
  | [tag, payload] =>
      match CurveType.parseTag? tag with
      | some curve => some { curve := curve, payload := payload }
      | none => none
  | _ => none

theorem render_eq (a : TaggedAddress) : a.render = a.curve.tag ++ ":" ++ a.payload := by
  rfl

end KanariCrypto