--[[kotone
id = "tilt-high-hr-reminder"
name = "持续高心率呼吸补水提醒"
description = "连续处于高心率状态达到设定时长后，温柔提醒玩家深呼吸、放松肩颈并喝口水（默认关闭，需手动开启）。"
on = { state = "heartrate", when = "connected and zone == 'high'", for_secs = 15, reset_when = "not connected or zone ~= 'high'", cooldown_seconds = 180 }
default_enabled = false

[[params]]
id = "speak"
type = "boolean"
label = "开启语音提醒"
description = "开启后触发持续高心率时同时进行语音播报与悬浮窗提示；关闭则仅在悬浮窗展示提示行。"
default = true
tags = ["语音", "呼吸", "高心率"]
]]
local bpm = math.floor(tonumber(state("heartrate.bpm")) or 0)
local secs = math.floor(tonumber(state("heartrate.highDurationSeconds")) or 15)

if args.speak ~= false then
  say(string.format("你已经连续 %d 秒心率维持在 %d 左右了，打完这波记得深呼吸、喝口水歇一下。", secs, bpm), { urgency = 1, expires = 14 })
end
line(string.format("持续高心率 · %d BPM 已维持 %d 秒，注意呼吸补水", bpm, secs), { tone = "warn" })
