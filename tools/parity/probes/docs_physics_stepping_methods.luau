-- parity-page: physics group="Documented: assemblies and mass"
-- The place's stepping method is a Studio setting. Check its encoding without changing the place.
for _, method in {Enum.PhysicsSteppingMethod.Default, Enum.PhysicsSteppingMethod.Fixed, Enum.PhysicsSteppingMethod.Adaptive} do
	print(method, method.Value, Enum.PhysicsSteppingMethod:FromValue(method.Value) == method)
end
