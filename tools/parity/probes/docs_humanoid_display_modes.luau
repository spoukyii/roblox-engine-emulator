-- parity-page: physics group="Documented: humanoids and seats"
-- The distance and health settings can be changed independently on a new Humanoid.
local humanoid = Instance.new("Humanoid")
for _, distance in {Enum.HumanoidDisplayDistanceType.Viewer, Enum.HumanoidDisplayDistanceType.Subject, Enum.HumanoidDisplayDistanceType.None} do
	humanoid.DisplayDistanceType = distance
	print(humanoid.DisplayDistanceType, humanoid.DisplayDistanceType.Value, humanoid.DisplayDistanceType == distance)
end
for _, health in {Enum.HumanoidHealthDisplayType.DisplayWhenDamaged, Enum.HumanoidHealthDisplayType.AlwaysOn, Enum.HumanoidHealthDisplayType.AlwaysOff} do
	humanoid.HealthDisplayType = health
	assert(humanoid.DisplayDistanceType == Enum.HumanoidDisplayDistanceType.None)
	print(humanoid.HealthDisplayType, humanoid.HealthDisplayType.Value, humanoid.HealthDisplayType == health)
end
humanoid:Destroy()
