-- Built-in fallback ProximityPrompt BillboardGui renderer.
-- Runs when Studio's CoreScripts/ProximityPrompt.lua is unavailable, fails its
-- shims, or when CoreScripts' ProximityPrompt did not attach a BillboardGui
-- for a shown Default-style prompt. Never interferes with Custom prompts.

local Players = game:GetService("Players")
local ProximityPromptService = game:GetService("ProximityPromptService")
local RunService = game:GetService("RunService")

local guard_mode = (...) == true

local LocalPlayer = Players.LocalPlayer
while not LocalPlayer do
	Players:GetPropertyChangedSignal("LocalPlayer"):Wait()
	LocalPlayer = Players.LocalPlayer
end

local PlayerGui = LocalPlayer:FindFirstChildOfClass("PlayerGui")
while not PlayerGui do
	LocalPlayer.ChildAdded:Wait()
	PlayerGui = LocalPlayer:FindFirstChildOfClass("PlayerGui")
end

local function get_screen_gui()
	local gui = PlayerGui:FindFirstChild("ProximityPrompts")
	if gui and gui:IsA("ScreenGui") then
		return gui
	end
	gui = Instance.new("ScreenGui")
	gui.Name = "ProximityPrompts"
	gui.ResetOnSpawn = false
	gui.Enabled = true
	gui.Parent = PlayerGui
	return gui
end

local function has_external_billboard(prompt)
	local gui = PlayerGui:FindFirstChild("ProximityPrompts")
	if not gui then
		return false
	end
	local adornee = prompt.Parent
	for _, child in ipairs(gui:GetChildren()) do
		if child:IsA("BillboardGui") and not child:GetAttribute("__rs_fallback_prompt") then
			if child.Adornee == adornee then
				return true
			end
		end
	end
	return false
end

local function badge_label(prompt, inputType)
	if inputType == Enum.ProximityPromptInputType.Touch then
		return if prompt.HoldDuration > 0 then "HOLD" else "TAP"
	elseif inputType == Enum.ProximityPromptInputType.Gamepad then
		local ok, name = pcall(function() return prompt.GamepadKeyCode.Name end)
		if ok and type(name) == "string" and name ~= "None" then
			return string.gsub(name, "^Button", "")
		end
		return "X"
	else
		local ok, name = pcall(function() return prompt.KeyboardKeyCode.Name end)
		if ok and type(name) == "string" and name ~= "None" then
			return name
		end
		return "E"
	end
end

local active = {} :: { [Instance]: () -> () }

local function destroy_prompt_ui(prompt)
	local cleanup = active[prompt]
	if cleanup then
		active[prompt] = nil
		pcall(cleanup)
	end
end

local function create_prompt_ui(prompt, inputType)
	if not prompt or not prompt.Parent then
		return
	end
	if prompt.Style == Enum.ProximityPromptStyle.Custom then
		return
	end
	destroy_prompt_ui(prompt)

	local gui = get_screen_gui()
	local billboard = Instance.new("BillboardGui")
	billboard.Name = "Prompt"
	billboard.AlwaysOnTop = true
	billboard.Active = true
	billboard.ResetOnSpawn = false
	billboard.Enabled = true
	billboard.Adornee = prompt.Parent
	billboard:SetAttribute("__rs_fallback_prompt", true)

	local frame = Instance.new("Frame")
	frame.Name = "PromptFrame"
	frame.AnchorPoint = Vector2.new(0.5, 0.5)
	frame.Position = UDim2.fromScale(0.5, 0.5)
	frame.Size = UDim2.fromScale(1, 1)
	frame.BackgroundColor3 = Color3.fromRGB(19, 22, 28)
	frame.BackgroundTransparency = 0.15
	frame.BorderSizePixel = 0
	frame.Parent = billboard

	local corner = Instance.new("UICorner")
	corner.CornerRadius = UDim.new(0, 10)
	corner.Parent = frame

	local stroke = Instance.new("UIStroke")
	stroke.Color = Color3.fromRGB(255, 255, 255)
	stroke.Transparency = 0.72
	stroke.Thickness = 1.5
	stroke.Parent = frame

	local badge = Instance.new("Frame")
	badge.Name = "InputBadge"
	badge.AnchorPoint = Vector2.new(0, 0.5)
	badge.Position = UDim2.new(0, 10, 0.5, 0)
	badge.Size = UDim2.fromOffset(42, 42)
	badge.BackgroundColor3 = Color3.fromRGB(255, 255, 255)
	badge.BackgroundTransparency = 0.12
	badge.BorderSizePixel = 0
	badge.Parent = frame

	local badgeCorner = Instance.new("UICorner")
	badgeCorner.CornerRadius = UDim.new(0, 8)
	badgeCorner.Parent = badge

	local badgeText = Instance.new("TextLabel")
	badgeText.Name = "KeyText"
	badgeText.Size = UDim2.fromScale(1, 1)
	badgeText.BackgroundTransparency = 1
	badgeText.Font = Enum.Font.GothamBold
	badgeText.TextColor3 = Color3.fromRGB(19, 22, 28)
	badgeText.TextSize = 15
	badgeText.Text = badge_label(prompt, inputType)
	badgeText.Parent = badge

	local actionLabel = Instance.new("TextLabel")
	actionLabel.Name = "ActionText"
	actionLabel.BackgroundTransparency = 1
	actionLabel.Font = Enum.Font.GothamBold
	actionLabel.TextColor3 = Color3.fromRGB(255, 255, 255)
	actionLabel.TextXAlignment = Enum.TextXAlignment.Left
	actionLabel.TextSize = 17
	actionLabel.TextTruncate = Enum.TextTruncate.AtEnd
	actionLabel.Parent = frame

	local objectLabel = Instance.new("TextLabel")
	objectLabel.Name = "ObjectText"
	objectLabel.BackgroundTransparency = 1
	objectLabel.Font = Enum.Font.GothamMedium
	objectLabel.TextColor3 = Color3.fromRGB(195, 202, 214)
	objectLabel.TextXAlignment = Enum.TextXAlignment.Left
	objectLabel.TextSize = 13
	objectLabel.TextTruncate = Enum.TextTruncate.AtEnd
	objectLabel.Parent = frame

	local barBg = Instance.new("Frame")
	barBg.Name = "HoldBarBg"
	barBg.AnchorPoint = Vector2.new(0, 1)
	barBg.Position = UDim2.new(0, 10, 1, -5)
	barBg.Size = UDim2.new(1, -20, 0, 4)
	barBg.BackgroundColor3 = Color3.fromRGB(255, 255, 255)
	barBg.BackgroundTransparency = 0.8
	barBg.BorderSizePixel = 0
	barBg.Visible = false
	barBg.Parent = frame

	local barFill = Instance.new("Frame")
	barFill.Name = "HoldBarFill"
	barFill.Size = UDim2.fromScale(0, 1)
	barFill.BackgroundColor3 = Color3.fromRGB(88, 179, 255)
	barFill.BorderSizePixel = 0
	barFill.Parent = barBg

	local button = Instance.new("TextButton")
	button.Name = "PromptButton"
	button.Size = UDim2.fromScale(1, 1)
	button.BackgroundTransparency = 1
	button.Text = ""
	button.AutoButtonColor = false
	button.Active = true
	button.ZIndex = 5
	button.Parent = frame

	local function refresh_layout()
		local action = prompt.ActionText
		if not action or action == "" then
			action = "Interact"
		end
		local obj = prompt.ObjectText or ""
		badgeText.Text = badge_label(prompt, inputType)
		actionLabel.Text = action
		objectLabel.Text = obj

		local hasObj = obj ~= ""
		objectLabel.Visible = hasObj
		if hasObj then
			actionLabel.Position = UDim2.new(0, 62, 0, 10)
			actionLabel.Size = UDim2.new(1, -72, 0, 22)
			objectLabel.Position = UDim2.new(0, 62, 0, 32)
			objectLabel.Size = UDim2.new(1, -72, 0, 18)
		else
			actionLabel.Position = UDim2.new(0, 62, 0.5, -11)
			actionLabel.Size = UDim2.new(1, -72, 0, 22)
		end

		local maxChars = math.max(#action, #obj)
		local width = math.clamp(78 + maxChars * 9, 148, 280)
		local height = if hasObj then 62 else 56
		local offset = prompt.UIOffset
		billboard.Size = UDim2.fromOffset(width, height)
		billboard.SizeOffset = Vector2.new(offset.X / width, offset.Y / height)
		billboard.Adornee = prompt.Parent
	end

	refresh_layout()
	billboard.Parent = gui

	local holding = false
	local holdConn = nil
	local holdStart = 0

	local function stop_hold_bar()
		if holdConn then
			holdConn:Disconnect()
			holdConn = nil
		end
		barBg.Visible = false
		barFill.Size = UDim2.fromScale(0, 1)
	end

	local conns = {}
	local function track(c)
		conns[#conns + 1] = c
	end

	track(prompt.Changed:Connect(function()
		pcall(refresh_layout)
	end))

	track(prompt.PromptButtonHoldBegan:Connect(function()
		local dur = prompt.HoldDuration
		if dur and dur > 0 then
			stop_hold_bar()
			holdStart = os.clock()
			barBg.Visible = true
			holdConn = RunService.RenderStepped:Connect(function()
				local alpha = math.clamp((os.clock() - holdStart) / dur, 0, 1)
				barFill.Size = UDim2.fromScale(alpha, 1)
				if alpha >= 1 then
					stop_hold_bar()
				end
			end)
		end
	end))

	track(prompt.PromptButtonHoldEnded:Connect(stop_hold_bar))

	local function can_click()
		return inputType == Enum.ProximityPromptInputType.Touch or prompt.ClickablePrompt ~= false
	end

	track(button.InputBegan:Connect(function(input)
		if not can_click() then
			return
		end
		if input.UserInputType == Enum.UserInputType.Touch
			or input.UserInputType == Enum.UserInputType.MouseButton1
		then
			holding = true
			prompt:InputHoldBegin()
		end
	end))

	track(button.InputEnded:Connect(function(input)
		if not holding then
			return
		end
		if input.UserInputType == Enum.UserInputType.Touch
			or input.UserInputType == Enum.UserInputType.MouseButton1
		then
			holding = false
			prompt:InputHoldEnd()
		end
	end))

	track(prompt.AncestryChanged:Connect(function()
		if not prompt.Parent then
			destroy_prompt_ui(prompt)
		end
	end))

	active[prompt] = function()
		if holding then
			holding = false
			pcall(function() prompt:InputHoldEnd() end)
		end
		stop_hold_bar()
		for _, c in ipairs(conns) do
			pcall(function() c:Disconnect() end)
		end
		conns = {}
		if billboard.Parent then
			billboard:Destroy()
		end
	end
end

local pending_shown = {} :: { [Instance]: boolean }

ProximityPromptService.PromptShown:Connect(function(prompt, inputType)
	if not prompt or prompt.Style == Enum.ProximityPromptStyle.Custom then
		return
	end
	pending_shown[prompt] = true
	if guard_mode then
		-- Give CoreScripts/ProximityPrompt a brief window to create its own
		-- BillboardGui. If it did not (e.g. failed CorePackage require on
		-- mobile), install our clean built-in fallback so prompts never go invisible.
		task.delay(0.05, function()
			if not pending_shown[prompt] or active[prompt] then
				return
			end
			if not has_external_billboard(prompt) then
				create_prompt_ui(prompt, inputType)
			end
		end)
	else
		create_prompt_ui(prompt, inputType)
	end
end)

ProximityPromptService.PromptHidden:Connect(function(prompt)
	pending_shown[prompt] = nil
	destroy_prompt_ui(prompt)
end)
