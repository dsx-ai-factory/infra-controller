// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"slices"
	"sort"
	"strconv"
	"strings"

	appcli "github.com/NVIDIA/infra-controller/rest-api/cli/pkg"
	"github.com/NVIDIA/infra-controller/rest-api/openapi"
	"github.com/google/uuid"
)

// generatedCommandAliases records generated REST leaves already covered by a
// specialized interactive command with a different name. The specialized
// handlers keep their richer prompts and output.
var generatedCommandAliases = map[string]string{
	"machine dpu-machines get":                                          "machine dpu get",
	"rack bringup bringup-rack":                                         "rack bringup",
	"rack firmware-update firmware-update-rack":                         "rack firmware",
	"rack power-control power-control-rack":                             "rack power",
	"rack validate validate-rack":                                       "rack validate",
	"task get":                                                          "rack task get",
	"task cancel cancel-task":                                           "rack task cancel",
	"tray firmware-update firmware-update-tray":                         "tray firmware",
	"tray power-control power-control-tray":                             "tray power",
	"tray validate validate-tray":                                       "tray validate",
	"tenant-identity or-update create":                                  "tenant-identity update",
	"tenant-identity or-update-tenant-identity-token-delegation create": "tenant-identity token-delegation update",
	"tenant-identity tenant-identity-token-delegation get":              "tenant-identity token-delegation get",
	"tenant-identity tenant-identity-token-delegation delete":           "tenant-identity token-delegation delete",
	"user get": "user current",
}

// generatedCommandExclusions maps a generated REST command to its reviewed
// exclusion reason. It is intentionally empty: every current REST operation
// is available in the interactive interface.
var generatedCommandExclusions = map[string]string{}

var embeddedGeneratedSpec = func() *appcli.Spec {
	spec, err := appcli.ParseSpec(openapi.Spec)
	if err != nil {
		panic(fmt.Sprintf("parsing embedded OpenAPI spec for TUI commands: %v", err))
	}
	return spec
}()

var embeddedGeneratedCommandInfos = appcli.GeneratedCommandInfos(embeddedGeneratedSpec)

func appendGeneratedCommands(commands []Command) []Command {
	return appendGeneratedCommandInfos(commands, embeddedGeneratedCommandInfos)
}

func appendGeneratedCommandInfos(commands []Command, infos []appcli.GeneratedCommandInfo) []Command {
	registered := make(map[string]int, len(commands))
	for index, command := range commands {
		registered[command.Name] = index
	}

	generated := make([]Command, 0, len(infos))
	for _, info := range infos {
		index, exists := registered[info.Name]
		if exists {
			switch info.Name {
			case "ip-block create", "ip-block update", "ip-block list", "ip-block get", "ip-block delete",
				"vpc-prefix create", "vpc-prefix update", "vpc-prefix list", "vpc-prefix get", "vpc-prefix delete":
				// Bare commands and positional selections keep their interactive
				// handlers. Options go through generated parsing, including help,
				// filters, empty metadata, and diagnostics for misplaced flags.
				wizard := commands[index].Run
				commands[index].Run = func(s *Session, args []string) error {
					if slices.ContainsFunc(args, isGeneratedFlagToken) {
						return runGeneratedTUICommand(s, info, args)
					}
					return wizard(s, args)
				}
			}
			continue
		}
		if _, excluded := generatedCommandExclusions[info.Name]; excluded {
			continue
		}

		info := info
		generated = append(generated, Command{
			Name:        info.Name,
			Description: info.Description,
			Sensitive:   generatedCommandHasSensitiveInput(info),
			Run: func(s *Session, args []string) error {
				return runGeneratedTUICommand(s, info, args)
			},
		})
	}
	sort.Slice(generated, func(i, j int) bool {
		return generated[i].Name < generated[j].Name
	})
	return append(commands, generated...)
}

// runGeneratedTUICommand resolves interactive input before invoking the generated
// CLI, preserving the boundary between options and resource IDs.
func runGeneratedTUICommand(s *Session, info appcli.GeneratedCommandInfo, args []string) error {
	return runGeneratedTUICommandWithSelection(s, info, args, commandSuggestion{})
}

// runGeneratedTUICommandWithSelection executes the rack ID that the operator
// accepted in the REPL. A typed command resolves its input against inventory.
func runGeneratedTUICommandWithSelection(s *Session, info appcli.GeneratedCommandInfo, args []string, selected commandSuggestion) error {
	if s == nil || s.Client == nil {
		return fmt.Errorf("interactive session client is required")
	}

	flagArgs, positionalArgs, err := splitGeneratedArguments(info, args)
	if err != nil {
		return err
	}
	if generatedBoolOptionEnabled(info, flagArgs, "help", "h") {
		return appcli.RunGeneratedCommand(embeddedGeneratedSpec, s.Client, info.Name, args)
	}
	if err := validateGeneratedBodyArguments(info, flagArgs); err != nil {
		return err
	}
	confirmed := false
	if info.Method != http.MethodGet && generatedSiteScopeReadsStdinBody(s, info, flagArgs) {
		// Reading the body consumes the rest of stdin, so confirm first. This
		// keeps the confirm-then-body order used when --data-file - is passed
		// through to the request.
		ok, confirmErr := confirmGeneratedCommand(info)
		if confirmErr != nil || !ok {
			return confirmErr
		}
		confirmed = true
	}
	flagArgs, err = persistGeneratedSiteScopeFromArgs(s, info, flagArgs)
	if err != nil {
		return err
	}
	flagArgs, err = addRequiredGeneratedQueryFlags(s, info, flagArgs)
	if err != nil {
		return err
	}
	if generatedCommandRequiresSiteScope(info, flagArgs) &&
		strings.TrimSpace(s.Scope.SiteID) == "" &&
		s.Resolver != nil {
		if _, err = requireSiteScope(s, fmt.Sprintf("%s requires a site. Select a site.", info.Name)); err != nil {
			return err
		}
	}
	positionalArgs, bodyContext, err := resolveGeneratedPathParameters(s, info, positionalArgs, selected)
	if err != nil {
		return err
	}
	var proceed bool
	flagArgs, proceed, err = addMachineDeleteForceFlag(info, flagArgs, positionalArgs)
	if err != nil || !proceed {
		return err
	}

	flagArgs, err = addGeneratedBodyForm(s, info, flagArgs, bodyContext)
	if err != nil {
		return err
	}

	flagArgs, err = addGeneratedScopeFlags(s, info, flagArgs)
	if err != nil {
		return err
	}
	flagArgs, err = validateGeneratedSiteSelections(s, info, flagArgs)
	if err != nil {
		return err
	}
	if selected.rackID != "" && info.Method != http.MethodGet {
		// JSON entered at the body prompt can name a different site after
		// the operator selects the rack. Check it before confirming the write.
		err = selected.validateRackRequestSite(info, flagArgs)
		if err != nil {
			return err
		}
	}
	if generatedCommandSupportsPagination(info) &&
		!hasGeneratedOption(info, flagArgs, "all", "page-number", "page-size") {
		flagArgs = append(flagArgs, "--all")
	}
	preparedArgs := flagArgs
	if len(positionalArgs) > 0 {
		// Resolved IDs can begin with a dash, including IDs supplied by a picker.
		// The second CLI parse must not interpret them as options.
		preparedArgs = append(preparedArgs, "--")
		preparedArgs = append(preparedArgs, positionalArgs...)
	}

	if info.Method != http.MethodGet && !confirmed {
		ok, confirmErr := confirmGeneratedCommand(info)
		if confirmErr != nil || !ok {
			return confirmErr
		}
	}

	logGeneratedCommand(s, info, preparedArgs)
	return appcli.RunGeneratedCommandWithResponseHandler(embeddedGeneratedSpec, s.Client, info.Name, preparedArgs, func(response []byte) error {
		if info.Method != http.MethodGet && s.Cache != nil {
			s.Cache.InvalidateAll()
		}
		switch info.Name {
		case "ip-block create", "ip-block update", "vpc-prefix create", "vpc-prefix update":
			_, err := parseMutationResponseRequiringID(response, info.Name)
			return err
		}
		return nil
	})
}

func confirmGeneratedCommand(info appcli.GeneratedCommandInfo) (bool, error) {
	return PromptConfirm(fmt.Sprintf("Run %s (%s)?", info.Name, info.Method))
}

func addMachineDeleteForceFlag(
	info appcli.GeneratedCommandInfo,
	args []string,
	positionalArgs []string,
) ([]string, bool, error) {
	if info.OperationID != "delete-machine" {
		return args, true, nil
	}

	forceProvided := hasGeneratedOption(info, args, "force")
	if forceProvided && !generatedBoolOptionEnabled(info, args, "force") {
		return args, true, nil
	}

	machineID := "the selected Machine"
	if len(positionalArgs) > 0 {
		machineID = positionalArgs[0]
	}
	force, err := PromptConfirm(fmt.Sprintf(
		"Force delete Machine %s? This deletes the Machine and its host, DPU, and BMC interfaces on the Site. Machines marked missing on Site can be force deleted without waiting 24 hours. Attached Instances require --allow-delete-with-instance, assigned Instance Types require --allow-delete-with-instance-type, and insufficient Allocation capacity requires --allow-delete-with-allocation. The Instance override also permits Instance Type removal and removes the Instance on the Site without a graceful workload shutdown; cleanup may forcibly restart the host. REST records are retained when Instance deletion is requested, Allocation capacity would be insufficient, or Site cleanup is incomplete. Retained missing Machines and Instances move to Error for deliberate cleanup by their owners. Incomplete Site cleanup returns HTTP 409; wait 5 seconds and repeat the same command with the same options until HTTP 202. Cleanup is not automatically retried.",
		machineID,
	))
	if err != nil {
		return args, false, err
	}
	if !force {
		return args, !forceProvided, nil
	}
	if forceProvided {
		return args, true, nil
	}
	return append(args, "--force=true"), true, nil
}

// generatedFlagValueRequirements includes the built-in help flags so execution
// and completion recognize the same option names when reading a flag's value.
func generatedFlagValueRequirements(info appcli.GeneratedCommandInfo) map[string]bool {
	flagTakesValue := map[string]bool{
		"help": false,
		"h":    false,
	}
	for _, flag := range info.Flags {
		flagTakesValue[flag.Name] = flag.TakesValue
	}
	return flagTakesValue
}

func splitGeneratedArguments(info appcli.GeneratedCommandInfo, args []string) ([]string, []string, error) {
	flagTakesValue := generatedFlagValueRequirements(info)
	var flagArgs []string
	for i := 0; i < len(args); {
		token := args[i]
		if token == "--" {
			return flagArgs, append([]string(nil), args[i+1:]...), nil
		}
		if !isGeneratedFlagToken(token) {
			if slices.ContainsFunc(args[i+1:], isGeneratedFlagToken) {
				return nil, nil, fmt.Errorf("options must appear before resource IDs for %s; use -- before a dash-prefixed ID", info.Name)
			}
			return flagArgs, append([]string(nil), args[i:]...), nil
		}

		name, hasInlineValue := generatedFlagName(token)
		takesValue, exists := flagTakesValue[name]
		if !exists {
			return nil, nil, fmt.Errorf("unknown option --%s for %s", name, info.Name)
		}
		flagArgs = append(flagArgs, token)
		i++
		if !takesValue || hasInlineValue {
			continue
		}
		if i >= len(args) || generatedOptionNeedsValue(flagTakesValue, args[i]) {
			return nil, nil, fmt.Errorf("option --%s requires a value", name)
		}
		flagArgs = append(flagArgs, args[i])
		i++
	}
	return flagArgs, nil, nil
}

func isGeneratedFlagToken(token string) bool {
	return len(token) > 1 && strings.HasPrefix(token, "-")
}

// generatedOptionNeedsValue reports whether the next token begins another
// option or ends option parsing. A dash-prefixed literal can use --flag=value.
func generatedOptionNeedsValue(flagTakesValue map[string]bool, next string) bool {
	if !isGeneratedFlagToken(next) {
		return false
	}
	name, _ := generatedFlagName(next)
	_, known := flagTakesValue[name]
	return next == "--" || known
}

func generatedFlagName(token string) (string, bool) {
	name := strings.TrimLeft(token, "-")
	if before, _, ok := strings.Cut(name, "="); ok {
		return before, true
	}
	return name, false
}

// validateRackRequestSite keeps the selected rack and the final request in
// the same site when an operator supplies siteId in an interactive body.
func (selected commandSuggestion) validateRackRequestSite(info appcli.GeneratedCommandInfo, args []string) error {
	siteID, _ := generatedOptionValue(info, args, "site-id")
	data, hasData := generatedOptionValue(info, args, "data")
	if hasData {
		var body struct {
			SiteID string `json:"siteId"`
		}
		err := json.Unmarshal([]byte(data), &body)
		if err != nil {
			return fmt.Errorf("reading rack request site: %w", err)
		}
		if body.SiteID != "" && !selected.matchesSite(body.SiteID) {
			return fmt.Errorf("rack selected in site %q, but the request body specifies site %q", selected.siteID, body.SiteID)
		}
	}
	if siteID != "" && !selected.matchesSite(siteID) {
		return fmt.Errorf("rack selected in site %q, but --site-id specifies %q", selected.siteID, siteID)
	}
	return nil
}

// matchesSite accepts the spellings of a site UUID recognized by the REST API.
func (selected commandSuggestion) matchesSite(siteID string) bool {
	if selected.siteID == siteID {
		return true
	}
	selectedID, err := uuid.Parse(selected.siteID)
	if err != nil {
		return false
	}
	requestID, err := uuid.Parse(siteID)
	return err == nil && selectedID == requestID
}

func resolveGeneratedPathParameters(
	s *Session,
	info appcli.GeneratedCommandInfo,
	args []string,
	selected commandSuggestion,
) ([]string, map[string]string, error) {
	resolved := append([]string(nil), args...)
	bodyContext := make(map[string]string)
	resolvedValues := map[string]string{
		"siteId": strings.TrimSpace(s.Scope.SiteID),
		"vpcId":  strings.TrimSpace(s.Scope.VpcID),
	}
	for i, parameter := range info.PathParameters {
		value := ""
		if i < len(resolved) {
			value = resolved[i]
		}
		descriptor := GeneratedPathResourceDescriptor(info.Name, parameter)
		if selected.rackID != "" && descriptor.ResourceType == "rack" {
			if !selected.matchesSite(s.Scope.SiteID) {
				return nil, nil, fmt.Errorf("selected rack belongs to site %q, but the command uses site %q", selected.siteID, s.Scope.SiteID)
			}
			if value == "" {
				return nil, nil, fmt.Errorf("missing rack argument for %s", info.Name)
			}
			resolved[i] = selected.rackID
			resolvedValues[parameter] = selected.rackID
			continue
		}
		descriptor.RegisteredSiteOnly = descriptor.ResourceType == "site" && generatedCommandRequiresRegisteredSite(info)

		if value == "" {
			switch descriptor.ResourceType {
			case "site":
				value = strings.TrimSpace(s.Scope.SiteID)
			case "vpc":
				value = strings.TrimSpace(s.Scope.VpcID)
			}
		}

		item, supported, err := s.ResolveGeneratedResource(
			context.Background(),
			descriptor,
			resolvedValues,
			generatedParameterLabel(parameter),
			value,
		)
		if err != nil {
			return nil, nil, err
		}
		if supported {
			value = item.ID
			if info.Name == "expected-machine update" && strings.TrimSpace(s.Scope.SiteID) == "" {
				// `ExpectedMachineUpdateRequest` has no `siteId`. An unscoped
				// session still needs the selected machine's Site for the SKU
				// query, which requires it; explicit Site scope already supplies it.
				bodyContext["siteId"] = item.Extra["siteId"]
			}
		} else if value == "" && descriptor.FreeFormReason == "" && s.Resolver != nil {
			return nil, nil, fmt.Errorf(
				"%s has no interactive selector for path parameter %s",
				info.Name,
				parameter,
			)
		} else if value == "" {
			value, err = PromptText(
				generatedParameterLabel(parameter),
				true,
			)
			if err != nil {
				return nil, nil, err
			}
		}

		if i < len(resolved) {
			resolved[i] = value
		} else {
			resolved = append(resolved, value)
		}
		resolvedValues[parameter] = value
	}
	return resolved, bodyContext, nil
}

func addRequiredGeneratedQueryFlags(s *Session, info appcli.GeneratedCommandInfo, args []string) ([]string, error) {
	out := append([]string(nil), args...)
	for _, parameter := range info.QueryParameters {
		if !parameter.Required {
			continue
		}

		value := ""
		resourceType := generatedResourceType(info, parameter.Name)
		if providedValue, provided := generatedOptionValue(info, out, parameter.FlagName); provided {
			if resourceType == "site" {
				setGeneratedSiteScopeFromID(s, providedValue)
			}
			continue
		}
		switch resourceType {
		case "site":
			value = strings.TrimSpace(s.Scope.SiteID)
		case "vpc":
			value = strings.TrimSpace(s.Scope.VpcID)
		}
		if value == "" && s.Resolver != nil && s.Resolver.HasFetcher(resourceType) {
			var item *NamedItem
			var err error
			if resourceType == "site" && generatedCommandRequiresRegisteredSite(info) {
				item, err = promptRegisteredSite(s, context.Background())
			} else {
				item, err = s.Resolver.Resolve(context.Background(), resourceType, generatedParameterLabel(parameter.Name))
			}
			if err != nil {
				return nil, err
			}
			value = item.ID
		}
		if value == "" {
			label := strings.TrimSpace(parameter.Description)
			if label == "" {
				label = generatedParameterLabel(parameter.Name)
			}
			var err error
			switch {
			case len(parameter.Enum) > 0:
				value, err = PromptChoice(label, parameter.Enum, "")
			case parameter.Type == "boolean":
				value, err = PromptChoice(label, []string{"true", "false"}, "")
			default:
				value, err = PromptText(label, true)
			}
			if err != nil {
				return nil, err
			}
		}

		if resourceType == "site" {
			setGeneratedSiteScopeFromID(s, value)
		}
		if parameter.Type == "boolean" {
			out = append(out, "--"+parameter.FlagName+"="+value)
		} else {
			out = append(out, "--"+parameter.FlagName, value)
		}
	}
	return out, nil
}

func generatedOptionValue(
	info appcli.GeneratedCommandInfo,
	args []string,
	name string,
) (string, bool) {
	// Scalar site flags use the last value. Repeatable filters omit an empty
	// string on the wire but preserve whitespace, even when REST rejects it.
	repeatableSite := name == "site-id" && slices.ContainsFunc(info.QueryParameters, func(p appcli.GeneratedCommandQueryParameter) bool {
		return p.FlagName == name && p.Repeatable
	})
	var value string
	var found bool
	for _, option := range generatedArgumentOptions(info, args) {
		if option.name != name {
			continue
		}
		value, found = strings.TrimSpace(option.value), true
		if name != "site-id" || (repeatableSite && option.value != "") {
			break
		}
	}
	return value, found
}

func persistGeneratedSiteScopeFromArgs(
	s *Session,
	info appcli.GeneratedCommandInfo,
	args []string,
) ([]string, error) {
	if siteID, ok := generatedOptionValue(info, args, "site-id"); ok {
		setGeneratedSiteScopeFromID(s, siteID)
	}
	if !generatedBodySuppliesPathSiteScope(info) {
		return args, nil
	}
	out, err := materializeGeneratedDataFile(info, args, generatedScopeIsEmpty(s))
	if err != nil {
		return nil, err
	}
	if data, ok := generatedOptionValue(info, out, "data"); ok {
		var body struct {
			SiteID string `json:"siteId"`
		}
		err = json.Unmarshal([]byte(data), &body)
		if err != nil {
			return nil, fmt.Errorf("reading request site: %w", err)
		}
		setGeneratedSiteScopeFromID(s, body.SiteID)
	}
	return out, nil
}

// generatedBodySuppliesPathSiteScope reports whether the request body's siteId
// must be known before a site-scoped path parameter can be resolved.
func generatedBodySuppliesPathSiteScope(info appcli.GeneratedCommandInfo) bool {
	if _, accepted := generatedRootBodyProperty(info, "site-id"); !accepted {
		return false
	}
	for _, parameter := range info.PathParameters {
		if GeneratedPathResourceDescriptor(info.Name, parameter).ScopeParameter == "siteId" {
			return true
		}
	}
	return false
}

// generatedScopeIsEmpty reports whether no site or VPC scope must be merged
// into the body, which is the only case where stdin can supply it.
func generatedScopeIsEmpty(s *Session) bool {
	return strings.TrimSpace(s.Scope.SiteID) == "" && strings.TrimSpace(s.Scope.VpcID) == ""
}

// generatedSiteScopeReadsStdinBody reports whether persistGeneratedSiteScopeFromArgs
// will read the request body from stdin.
func generatedSiteScopeReadsStdinBody(s *Session, info appcli.GeneratedCommandInfo, args []string) bool {
	dataFile, ok := generatedOptionValue(info, args, "data-file")
	return ok && dataFile == "-" && generatedScopeIsEmpty(s) && generatedBodySuppliesPathSiteScope(info)
}

func setGeneratedSiteScopeFromID(s *Session, siteID string) {
	siteID = strings.TrimSpace(siteID)
	if s == nil || siteID == "" || s.Scope.SiteID == siteID {
		return
	}
	if s.Resolver != nil && s.Cache != nil {
		setSiteScopeFromID(s, siteID)
		return
	}
	s.Scope.SiteID = siteID
	s.Scope.SiteName = siteID
	s.Scope.VpcID = ""
	s.Scope.VpcName = ""
	if s.Cache != nil {
		s.Cache.InvalidateFiltered()
	}
}

func generatedCommandRequiresSiteScope(
	info appcli.GeneratedCommandInfo,
	args []string,
) bool {
	resource, _, _ := strings.Cut(info.Name, " ")
	switch resource {
	case "domain", "automation", "dpu-machine", "rack", "rule", "task-run", "tray":
		// Guided forms and scalar body flags need a persisted scope so their
		// resource selectors use the correct Site. Opaque JSON already
		// carries its own siteId and remains an explicit escape hatch unless
		// a path or required query still needs scoped resource resolution.
		if !hasGeneratedOption(info, args, "data", "data-file") {
			return true
		}
		if len(info.PathParameters) > 0 {
			return true
		}
		for _, parameter := range info.QueryParameters {
			if parameter.Required &&
				CanonicalGeneratedResourceType(info.Name, parameter.Name) == "site" {
				return true
			}
		}
		return false
	default:
		return false
	}
}

func generatedResourceType(info appcli.GeneratedCommandInfo, parameter string) string {
	return CanonicalGeneratedResourceType(info.Name, parameter)
}

func camelToKebab(value string) string {
	var result strings.Builder
	for i, current := range []byte(value) {
		if current >= 'A' && current <= 'Z' {
			previousIsLower := i > 0 && value[i-1] >= 'a' && value[i-1] <= 'z'
			nextIsLower := i+1 < len(value) && value[i+1] >= 'a' && value[i+1] <= 'z'
			previousIsUpper := i > 0 && value[i-1] >= 'A' && value[i-1] <= 'Z'
			if result.Len() > 0 && (previousIsLower || previousIsUpper && nextIsLower) {
				result.WriteByte('-')
			}
			result.WriteByte(current - 'A' + 'a')
			continue
		}
		result.WriteByte(current)
	}
	return result.String()
}

func generatedParameterLabel(parameter string) string {
	label := strings.ReplaceAll(camelToKebab(parameter), "-", " ")
	if label == "" {
		return "Resource ID"
	}
	return strings.ToUpper(label[:1]) + label[1:]
}

func hasGeneratedBodyInput(info appcli.GeneratedCommandInfo, args []string) bool {
	if hasGeneratedOption(info, args, "data", "data-file") {
		return true
	}
	for _, field := range info.BodyFields {
		if hasGeneratedOption(info, args, field.FlagName) {
			return true
		}
	}
	return false
}

func validateGeneratedBodyArguments(info appcli.GeneratedCommandInfo, args []string) error {
	hasData := hasGeneratedOption(info, args, "data")
	hasDataFile := hasGeneratedOption(info, args, "data-file")
	if hasData && hasDataFile {
		return fmt.Errorf("--data and --data-file cannot be combined")
	}

	sourceFlag := ""
	switch {
	case hasData:
		sourceFlag = "data"
	case hasDataFile:
		sourceFlag = "data-file"
	default:
		return nil
	}
	for _, field := range info.BodyFields {
		if hasGeneratedOption(info, args, field.FlagName) {
			return fmt.Errorf("--%s cannot be combined with body field flag --%s", sourceFlag, field.FlagName)
		}
	}
	return nil
}

type generatedArgumentOption struct {
	index      int
	valueIndex int
	name       string
	value      string
	inline     bool
}

func generatedArgumentOptions(info appcli.GeneratedCommandInfo, args []string) []generatedArgumentOption {
	flagTakesValue := generatedFlagValueRequirements(info)

	var options []generatedArgumentOption
	for i := 0; i < len(args); {
		token := args[i]
		if token == "--" || !isGeneratedFlagToken(token) {
			break
		}
		name, inline := generatedFlagName(token)
		takesValue, exists := flagTakesValue[name]
		if !exists {
			i++
			continue
		}
		option := generatedArgumentOption{
			index:      i,
			valueIndex: -1,
			name:       name,
			inline:     inline,
		}
		if inline {
			_, option.value, _ = strings.Cut(token, "=")
		} else if takesValue && i+1 < len(args) {
			option.valueIndex = i + 1
			option.value = args[i+1]
			i++
		}
		options = append(options, option)
		i++
	}
	return options
}

func hasGeneratedOption(info appcli.GeneratedCommandInfo, args []string, names ...string) bool {
	wanted := make(map[string]struct{}, len(names))
	for _, name := range names {
		wanted[name] = struct{}{}
	}
	for _, option := range generatedArgumentOptions(info, args) {
		if _, exists := wanted[option.name]; exists {
			return true
		}
	}
	return false
}

func generatedBoolOptionEnabled(info appcli.GeneratedCommandInfo, args []string, names ...string) bool {
	wanted := make(map[string]struct{}, len(names))
	for _, name := range names {
		wanted[name] = struct{}{}
	}
	for _, option := range generatedArgumentOptions(info, args) {
		if _, exists := wanted[option.name]; !exists {
			continue
		}
		if !option.inline {
			return true
		}
		enabled, err := strconv.ParseBool(option.value)
		if err == nil && enabled {
			return true
		}
	}
	return false
}

func generatedCommandAcceptsFlag(info appcli.GeneratedCommandInfo, name string) bool {
	for _, flag := range info.Flags {
		if flag.Name == name {
			return true
		}
	}
	return false
}

func generatedCommandSupportsPagination(info appcli.GeneratedCommandInfo) bool {
	if !generatedCommandAcceptsFlag(info, "all") {
		return false
	}
	hasPageNumber := false
	hasPageSize := false
	for _, parameter := range info.QueryParameters {
		switch parameter.FlagName {
		case "page-number":
			hasPageNumber = true
		case "page-size":
			hasPageSize = true
		}
	}
	return hasPageNumber && hasPageSize
}

func generatedCommandHasSensitiveBody(info appcli.GeneratedCommandInfo) bool {
	if generatedSensitiveName(info.OperationID) {
		return true
	}
	for _, name := range info.BodyPropertyNames {
		if generatedSensitiveName(name) {
			return true
		}
	}
	return false
}

func generatedCommandHasSensitiveInput(info appcli.GeneratedCommandInfo) bool {
	if generatedCommandHasSensitiveBody(info) {
		return true
	}
	for _, flag := range info.Flags {
		if generatedSensitiveName(flag.Name) {
			return true
		}
	}
	return false
}

func generatedSensitiveName(name string) bool {
	normalized := strings.NewReplacer("-", "", "_", "").Replace(strings.ToLower(name))
	for _, fragment := range []string{"credential", "authenticationdata", "password", "secret", "token", "privatekey"} {
		if strings.Contains(normalized, fragment) {
			return true
		}
	}
	return false
}

func addGeneratedScopeFlags(s *Session, info appcli.GeneratedCommandInfo, args []string) ([]string, error) {
	out := append([]string(nil), args...)
	queryFlags := make(map[string]struct{}, len(info.QueryParameters))
	for _, parameter := range info.QueryParameters {
		queryFlags[parameter.FlagName] = struct{}{}
	}

	scopes := []struct {
		flagName string
		jsonName string
		value    string
	}{
		{flagName: "site-id", jsonName: "siteId", value: strings.TrimSpace(s.Scope.SiteID)},
		{flagName: "vpc-id", jsonName: "vpcId", value: strings.TrimSpace(s.Scope.VpcID)},
	}
	for _, scope := range scopes {
		if scope.value == "" {
			continue
		}
		if _, accepted := queryFlags[scope.flagName]; accepted && !hasGeneratedOption(info, out, scope.flagName) {
			out = append(out, "--"+scope.flagName, scope.value)
		}

		jsonName, accepted := generatedRootBodyProperty(info, scope.flagName)
		if !accepted || hasGeneratedOption(info, out, scope.flagName) {
			continue
		}
		if hasGeneratedOption(info, out, "data-file") {
			var err error
			out, err = materializeGeneratedDataFile(info, out, false)
			if err != nil {
				return nil, err
			}
		}
		if hasGeneratedOption(info, out, "data") {
			var err error
			out, err = mergeGeneratedDataField(info, out, jsonName, scope.value)
			if err != nil {
				return nil, err
			}
			continue
		}
		if bodyField, scalar := generatedBodyField(info, scope.flagName); scalar {
			out = append(out, "--"+bodyField.FlagName, scope.value)
		}
	}
	return out, nil
}

func generatedRootBodyProperty(info appcli.GeneratedCommandInfo, flagName string) (string, bool) {
	for _, name := range info.RootBodyProperties {
		if camelToKebab(name) == flagName {
			return name, true
		}
	}
	return "", false
}

func generatedBodyField(info appcli.GeneratedCommandInfo, flagName string) (appcli.GeneratedCommandBodyField, bool) {
	for _, field := range info.BodyFields {
		if field.FlagName == flagName {
			return field, true
		}
	}
	return appcli.GeneratedCommandBodyField{}, false
}

func materializeGeneratedDataFile(info appcli.GeneratedCommandInfo, args []string, allowStdin bool) ([]string, error) {
	out := append([]string(nil), args...)
	for _, option := range generatedArgumentOptions(info, out) {
		if option.name != "data-file" {
			continue
		}
		if option.value == "" {
			return nil, fmt.Errorf("option --data-file requires a path")
		}
		if option.value == "-" && !allowStdin {
			return nil, fmt.Errorf("--data-file - cannot be combined with active site or VPC scope in interactive mode; use the hidden JSON prompt or --data")
		}
		body, err := appcli.ReadBodyInput("", option.value)
		if err != nil {
			return nil, err
		}
		if option.inline {
			out[option.index] = "--data=" + string(body)
		} else {
			out[option.index] = "--data"
			out[option.valueIndex] = string(body)
		}
		return out, nil
	}
	return out, nil
}

func mergeGeneratedDataField(
	info appcli.GeneratedCommandInfo,
	args []string,
	jsonName string,
	value string,
) ([]string, error) {
	out := append([]string(nil), args...)
	for _, option := range generatedArgumentOptions(info, out) {
		if option.name != "data" {
			continue
		}

		var body interface{}
		decoder := json.NewDecoder(strings.NewReader(option.value))
		decoder.UseNumber()
		if err := decoder.Decode(&body); err != nil {
			return nil, fmt.Errorf("request body is not JSON: %w", err)
		}
		if err := decoder.Decode(&struct{}{}); err == nil {
			return nil, fmt.Errorf("request body is not JSON: multiple JSON values")
		} else if !errors.Is(err, io.EOF) {
			return nil, fmt.Errorf("request body is not JSON: %w", err)
		}
		switch typed := body.(type) {
		case map[string]interface{}:
			if _, exists := typed[jsonName]; !exists {
				typed[jsonName] = value
			}
		case []interface{}:
			for i, item := range typed {
				object, ok := item.(map[string]interface{})
				if !ok {
					return nil, fmt.Errorf("request body item %d must be a JSON object to apply scoped %s", i, jsonName)
				}
				if _, exists := object[jsonName]; !exists {
					object[jsonName] = value
				}
			}
		default:
			return nil, fmt.Errorf("request body must be a JSON object or array of objects to apply scoped %s", jsonName)
		}
		merged, err := json.Marshal(body)
		if err != nil {
			return nil, fmt.Errorf("adding scoped %s to request body: %w", jsonName, err)
		}
		if option.inline {
			out[option.index] = "--data=" + string(merged)
		} else {
			out[option.valueIndex] = string(merged)
		}
		return out, nil
	}
	return out, nil
}

func logGeneratedCommand(s *Session, info appcli.GeneratedCommandInfo, args []string) {
	parts := []string{"nicocli"}
	if strings.TrimSpace(s.ConfigPath) != "" {
		parts = append(parts, "--config", s.ConfigPath)
	}
	parts = append(parts, strings.Fields(info.Name)...)
	parts = append(parts, redactGeneratedCommandArgs(info, args)...)
	for i, part := range parts {
		parts[i] = quoteShellCommandArgument(part)
	}
	fmt.Printf("%s %s\n", Dim("INFO:"), strings.Join(parts, " "))
}

func quoteShellCommandArgument(value string) string {
	if value != "" && strings.IndexFunc(value, func(char rune) bool {
		return !strings.ContainsRune("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_@%+=:,./-", char)
	}) == -1 {
		return value
	}
	return "'" + strings.ReplaceAll(value, "'", "'\"'\"'") + "'"
}

func redactGeneratedCommandArgs(info appcli.GeneratedCommandInfo, args []string) []string {
	out := append([]string(nil), args...)
	for _, option := range generatedArgumentOptions(info, out) {
		sensitive := option.name == "data" || generatedSensitiveName(option.name)
		if !sensitive {
			continue
		}
		if option.inline {
			out[option.index] = strings.SplitN(out[option.index], "=", 2)[0] + "=<redacted>"
			continue
		}
		if option.valueIndex >= 0 {
			out[option.valueIndex] = "<redacted>"
		}
	}
	return out
}
