-- parity-page: physics group="Documented: collisions"
-- Check every value the engine can store for a mesh's collision approximation.
for _, fidelity in {Enum.CollisionFidelity.Default, Enum.CollisionFidelity.Hull, Enum.CollisionFidelity.Box,
	Enum.CollisionFidelity.PreciseConvexDecomposition, Enum.CollisionFidelity.Tunable} do
	print(fidelity, fidelity.Value, Enum.CollisionFidelity:FromValue(fidelity.Value) == fidelity)
end
