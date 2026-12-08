--[[kotone
id = "clutch-calm-whisper"
name = "紧张骤升轻声稳心"
description = "残局或恐怖画面导致心率在 10 秒内突然飙升且达到门槛时，轻声提醒稳住呼吸节奏（默认关闭，需手动开启）。"
on = { event = ["heartrate.spike"], cooldown_seconds = 60 }
default_enabled = false

[[params]]
id = "min_bpm"
type = "number"
label = "触发提醒的最低心率（BPM）"
description = "发生 10 秒心率骤升时，只有实时心率达到或超过该数值才轻声稳心提示，避免日常轻微波动打扰。"
default = 105
min = 70
max = 200
tags = ["心率", "门槛", "残局"]
]]
local bpm = math.floor(tonumber(args.bpm) or 0)
local delta = math.floor(tonumber(args.delta10s) or 0)
local min_bpm = math.floor(tonumber(args.min_bpm) or 105)

if bpm < min_bpm then
  return
end

say(string.format("心率一下冲到 %d 了，先呼一口气，稳住手上的节奏。", bpm), { urgency = 1, expires = 10 })
line(string.format("心率骤升 · %d BPM（+%d）· 稳住呼吸", bpm, delta), { tone = "warn" })
