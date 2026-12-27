-- parity-page: physics group="Documented: humanoids and seats"
-- Game scripts can read the enum even though writing Humanoid.CollisionType requires a plugin.
for _, kind in {Enum.HumanoidCollisionType.OuterBox, Enum.HumanoidCollisionType.InnerBox} do
	print(kind, kind.Value, Enum.HumanoidCollisionType:FromValue(kind.Value) == kind)
end
