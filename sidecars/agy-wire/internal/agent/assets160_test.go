package agent

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestAssetsMatch160Text(t *testing.T) {
	system := RenderSystemPrompt("/h", "/w", "c", "", nil, "", "")
	guide := "Guide and live docs workflow for Google Antigravity (AGY, `agy` CLI, App, IDE, extensions, Python SDK)."
	if !strings.Contains(system, guide) || !strings.Contains(system, "pay-as-you-go (PAYG)") {
		t.Fatal("系统提示的 antigravity-guide 不是 1.6.0 文案")
	}
	if !strings.Contains(system, "Never write `sidecar://` links or `<automation-card>` tags: nothing there opens them.") {
		t.Fatal("cli_overrides 缺 automation-card 禁止项")
	}
	newSwarm := "`model` switches a `waiting` or `stopped` worker, a `<name>-<k>` group by base name, all live workers you manage (`name:\"all\"`), or yourself (when `name` is your own name or omitted) to another model"
	var tools []struct {
		FunctionDeclarations []struct {
			Name        string `json:"name"`
			Description string `json:"description"`
		} `json:"functionDeclarations"`
	}
	if err := json.Unmarshal(builtinToolsRaw, &tools); err != nil {
		t.Fatal(err)
	}
	swarm := ""
	for _, declaration := range tools[0].FunctionDeclarations {
		if declaration.Name == "swarm" {
			swarm = declaration.Description
		}
	}
	if !strings.Contains(swarm, newSwarm) {
		t.Fatal("swarm.model 描述不是 1.6.0 文案")
	}
	if strings.Contains(string(builtinToolsRaw), "`model` switches a `waiting` worker") {
		t.Fatal("swarm 仍含旧描述")
	}
}

func TestAvailableCommandsIncludeUsage(t *testing.T) {
	var commands []struct {
		Name        string `json:"name"`
		Description string `json:"description"`
	}
	if err := json.Unmarshal(sessionTemplates().AvailableCommands, &commands); err != nil {
		t.Fatal(err)
	}
	if len(commands) != 14 {
		t.Fatalf("availableCommands = %d 项,应为 14", len(commands))
	}
	last := commands[len(commands)-1]
	if last.Name != "usage" || last.Description != "Show session token usage and account quota" {
		t.Fatalf("最后一项命令 = %+v", last)
	}
	var guide string
	for _, command := range commands {
		if command.Name == "antigravity-guide" {
			guide = command.Description
		}
	}
	if !strings.HasPrefix(guide, "Guide and live docs workflow") {
		t.Fatalf("guide 命令描述未更新: %q", guide)
	}
}
