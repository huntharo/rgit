namespace RgitSpec.Queries

/-- A revision range is computed from reachability, independent of traversal
order, timestamps, hash format, and the reference storage format. -/
def symmetricRange (left right : Bool) : Bool :=
  (left || right) && !(left && right)

end RgitSpec.Queries
