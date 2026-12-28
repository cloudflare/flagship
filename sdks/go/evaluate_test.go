package flagship

import (
	"bytes"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strconv"
	"strings"
	"testing"
)

type vectorSuite struct {
	Cases  []vectorCase `json:"cases"`
	Murmur []murmurCase `json:"murmur"`
}

type vectorCase struct {
	Name        string          `json:"name"`
	Definitions json.RawMessage `json:"definitions"`
	AccountID   string          `json:"accountId"`
	FlagKey     string          `json:"flagKey"`
	Context     json.RawMessage `json:"context"`
	Now         int64           `json:"now"`
	Expected    json.RawMessage `json:"expected"`
}

type murmurCase struct {
	Name     string `json:"name"`
	Input    string `json:"input"`
	Seed     uint32 `json:"seed"`
	Expected uint32 `json:"expected"`
}

func loadVectorSuite(t *testing.T) vectorSuite {
	t.Helper()
	_, thisFile, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	path := filepath.Join(filepath.Dir(thisFile), "..", "..", "spec", "local-evaluation", "cases.json")
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read cases.json: %v", err)
	}
	var suite vectorSuite
	if err := json.Unmarshal(data, &suite); err != nil {
		t.Fatalf("parse cases.json: %v", err)
	}
	return suite
}

func decodeUseNumber(t *testing.T, raw json.RawMessage, dest any) {
	t.Helper()
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	if err := dec.Decode(dest); err != nil {
		t.Fatalf("decode: %v\nraw: %s", err, raw)
	}
}

func TestJSString(t *testing.T) {
	tests := []struct {
		name  string
		value any
		want  string
	}{
		{"true", true, "true"},
		{"false", false, "false"},
		{"int", 1, "1"},
		{"zero", 0, "0"},
		{"neg-zero", math.Copysign(0, -1), "0"},
		{"pos-zero", 0.0, "0"},
		{"one-float", 1.0, "1"},
		{"one-half", 1.5, "1.5"},
		{"1e21", 1e21, "1e+21"},
		{"1e-7", 1e-7, "1e-7"},
		{"1e-6", 1e-6, "0.000001"},
		{"1e20", 1e20, "100000000000000000000"},
		{"inf", math.Inf(1), "Infinity"},
		{"-inf", math.Inf(-1), "-Infinity"},
		{"nan", math.NaN(), "NaN"},
		{"string", "hello", "hello"},
		{"json-number", json.Number("1.5"), "1.5"},
		{"json-number-1e21", json.Number("1e21"), "1e+21"},
		{"null", nil, "null"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := jsString(tt.value)
			if got != tt.want {
				t.Fatalf("jsString(%v) = %q, want %q", tt.value, got, tt.want)
			}
		})
	}
}

func TestJSStringBoolNotInt(t *testing.T) {
	if jsString(true) == jsString(1) {
		t.Fatal("bool true must not stringify like int 1")
	}
}

func TestJSNumber(t *testing.T) {
	tests := []struct {
		name  string
		value any
		want  float64
		nan   bool
	}{
		{"true", true, 1, false},
		{"false", false, 0, false},
		{"int", 42, 42, false},
		{"float", 1.5, 1.5, false},
		{"empty", "", 0, true},
		{"spaces", "   ", 0, true},
		{"tabs", "\t\n", 0, true},
		{"hex", "0x10", 16, false},
		{"octal", "0o10", 8, false},
		{"binary", "0b10", 2, false},
		{"Infinity", "Infinity", math.Inf(1), false},
		{"-Infinity", "-Infinity", math.Inf(-1), false},
		{"inf", "inf", 0, true},
		{"nan-str", "nan", 0, true},
		{"underscore", "1_000", 0, true},
		{"trim", "  42  ", 42, false},
		{"bad", "not-a-number", 0, true},
		{"json-number", json.Number("3.25"), 3.25, false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := jsNumber(tt.value)
			if tt.nan {
				if !math.IsNaN(got) {
					t.Fatalf("jsNumber(%v) = %v, want NaN", tt.value, got)
				}
				return
			}
			if got != tt.want {
				t.Fatalf("jsNumber(%v) = %v, want %v", tt.value, got, tt.want)
			}
		})
	}
}

func TestSharedVectors(t *testing.T) {
	suite := loadVectorSuite(t)
	for _, c := range suite.Cases {
		c := c
		t.Run(c.Name, func(t *testing.T) {
			var defs struct {
				Flags map[string]json.RawMessage `json:"flags"`
			}
			decodeUseNumber(t, c.Definitions, &defs)
			rawFlag, ok := defs.Flags[c.FlagKey]
			if !ok {
				t.Fatalf("flag %q missing from definitions", c.FlagKey)
			}
			flagDef, err := decodeEvalFlag(rawFlag)
			if err != nil {
				t.Fatalf("decode flag: %v", err)
			}

			var context map[string]any
			decodeUseNumber(t, c.Context, &context)

			var expected map[string]any
			decodeUseNumber(t, c.Expected, &expected)

			if _, hasError := expected["error"]; hasError {
				_, err := evaluateFlagAt(flagDef, context, c.AccountID, c.Now)
				if err == nil {
					t.Fatal("expected FlagConfigError")
				}
				if _, ok := err.(*flagConfigError); !ok {
					t.Fatalf("err type = %T, want *flagConfigError", err)
				}
				return
			}

			if oneOf, ok := expected["reasonOneOf"].([]any); ok {
				result, err := evaluateFlagAt(flagDef, context, c.AccountID, c.Now)
				if err != nil {
					t.Fatal(err)
				}
				for _, candidate := range oneOf {
					if string(result.Reason) == candidate.(string) {
						return
					}
				}
				t.Fatalf("reason %q not in %v", result.Reason, oneOf)
				return
			}

			result, err := evaluateFlagAt(flagDef, context, c.AccountID, c.Now)
			if err != nil {
				t.Fatal(err)
			}

			wantValue := expected["value"]
			wantVariant, _ := expected["variant"].(string)
			wantReason, _ := expected["reason"].(string)

			if !valuesEqual(result.Value, wantValue) {
				t.Fatalf("value = %#v (%T), want %#v (%T)", result.Value, result.Value, wantValue, wantValue)
			}
			if result.Variant != wantVariant {
				t.Fatalf("variant = %q, want %q", result.Variant, wantVariant)
			}
			if string(result.Reason) != wantReason {
				t.Fatalf("reason = %q, want %q", result.Reason, wantReason)
			}
		})
	}
}

func TestMurmurVectors(t *testing.T) {
	suite := loadVectorSuite(t)
	for _, m := range suite.Murmur {
		m := m
		t.Run(m.Name, func(t *testing.T) {
			got := murmurhash3(m.Input, m.Seed)
			if got != m.Expected {
				t.Fatalf("murmurhash3(%q, %d) = %d, want %d", m.Input, m.Seed, got, m.Expected)
			}
		})
	}
}

func TestOrdersInfinityViaJSNumber(t *testing.T) {
	flagDef := evalFlag{
		Key:              "inf",
		Enabled:          true,
		DefaultVariation: "none",
		Variations:       map[string]any{"none": "none", "hit": "hit"},
		Rules: []evalRule{{
			Conditions: []any{map[string]any{
				"attribute": "v",
				"operator":  "greater_than",
				"value":     json.Number("1"),
			}},
			ServeVariation: "hit",
		}},
	}
	result, err := evaluateFlag(flagDef, map[string]any{"v": math.Inf(1)}, "acct")
	if err != nil {
		t.Fatal(err)
	}
	if result.Reason != ReasonTargetingMatch || result.Value != "hit" {
		t.Fatalf("result = %#v", result)
	}
}

func valuesEqual(got, want any) bool {
	// json.Number vs float/int from expected comparison.
	switch g := got.(type) {
	case json.Number:
		switch w := want.(type) {
		case json.Number:
			gf, gerr := g.Float64()
			wf, werr := w.Float64()
			if gerr == nil && werr == nil {
				return gf == wf
			}
			return g.String() == w.String()
		case float64:
			gf, err := g.Float64()
			return err == nil && gf == w
		case int:
			gi, err := g.Int64()
			return err == nil && gi == int64(w)
		case int64:
			gi, err := g.Int64()
			return err == nil && gi == w
		}
	}
	return reflect.DeepEqual(got, want)
}

// evalCondition decodes a single condition from JSON and evaluates it, so the
// tests exercise the same map shape that decodeEvalFlag produces.
func evalCondition(t *testing.T, conditionJSON string, context map[string]any) bool {
	t.Helper()
	decoder := json.NewDecoder(strings.NewReader(conditionJSON))
	decoder.UseNumber()
	var condition map[string]any
	if err := decoder.Decode(&condition); err != nil {
		t.Fatalf("decode condition: %v", err)
	}
	return evaluateCondition(condition, context, 0)
}

func TestConditionCaseInsensitiveStrict(t *testing.T) {
	cases := []struct {
		name   string
		fields string
		want   bool
	}{
		{"absent", ``, false},
		{"true", `,"case_sensitive":true`, false},
		{"false", `,"case_sensitive":false`, true},
		{"null", `,"case_sensitive":null`, false},
		{"string", `,"case_sensitive":"no"`, false},
		{"string false", `,"case_sensitive":"false"`, false},
		{"zero", `,"case_sensitive":0`, false},
		{"object", `,"case_sensitive":{}`, false},
		{"array", `,"case_sensitive":[false]`, false},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			got := evalCondition(t, `{"attribute":"plan","operator":"equals","value":"Pro"`+c.fields+`}`, map[string]any{"plan": "PRO"})
			if got != c.want {
				t.Fatalf("matched = %v, want %v", got, c.want)
			}
		})
	}
}

func TestMalformedConditionCaseSensitiveDoesNotBreakSnapshot(t *testing.T) {
	flags := map[string]json.RawMessage{
		"bad": json.RawMessage(`{"key":"bad","enabled":true,"default_variation":"off","variations":{"off":false,"on":true},` +
			`"rules":[{"conditions":[{"attribute":"plan","operator":"equals","value":"Pro","case_sensitive":"no"}],"serve_variation":"on"}]}`),
		"ok": json.RawMessage(`{"key":"ok","enabled":true,"default_variation":"off","variations":{"off":false,"on":true},` +
			`"rules":[{"conditions":[{"attribute":"plan","operator":"equals","value":"Pro","case_sensitive":false}],"serve_variation":"on"}]}`),
	}
	snapshot := newDefinitionsSnapshot("etag", flags)
	ctx := map[string]any{"plan": "PRO"}

	bad, found, err := snapshot.get("bad")
	if err != nil || !found {
		t.Fatalf("bad flag: found=%v err=%v", found, err)
	}
	result, err := evaluateFlag(bad, ctx, "acct")
	if err != nil || result.Reason != ReasonDefault {
		t.Fatalf("malformed case_sensitive should stay case-sensitive: %#v, %v", result, err)
	}

	ok, found, err := snapshot.get("ok")
	if err != nil || !found {
		t.Fatalf("ok flag: found=%v err=%v", found, err)
	}
	result, err = evaluateFlag(ok, ctx, "acct")
	if err != nil || result.Reason != ReasonTargetingMatch {
		t.Fatalf("case_sensitive=false should match: %#v, %v", result, err)
	}
}

func evaluateRuleJSON(t *testing.T, ruleJSON string, ctx map[string]any) EvaluationReason {
	t.Helper()
	raw := `{"key":"f","enabled":true,"default_variation":"off","variations":{"off":false,"on":true},"rules":[` + ruleJSON + `]}`
	flagDef, err := decodeEvalFlag(json.RawMessage(raw))
	if err != nil {
		t.Fatalf("decode flag: %v", err)
	}
	result, err := evaluateFlag(flagDef, ctx, "acct")
	if err != nil {
		t.Fatalf("evaluate: %v", err)
	}
	return result.Reason
}

func TestCaseSensitiveIsPerCondition(t *testing.T) {
	ctx := map[string]any{"plan": "PRO", "country": "FR"}
	insensitivePlan := `{"attribute":"plan","operator":"equals","value":"pro","case_sensitive":false}`
	sensitiveCountry := `{"attribute":"country","operator":"equals","value":"fr"}`

	cases := []struct {
		name string
		rule string
		want EvaluationReason
	}{
		{"sibling conditions are independent",
			`{"conditions":[` + insensitivePlan + `,` + sensitiveCountry + `],"serve_variation":"on"}`, ReasonDefault},
		{"each condition opts in on its own",
			`{"conditions":[` + insensitivePlan + `,{"attribute":"country","operator":"equals","value":"fr","case_sensitive":false}],"serve_variation":"on"}`, ReasonTargetingMatch},
		{"nested AND group, flag on the leaf",
			`{"conditions":[{"logical_operator":"AND","clauses":[` + insensitivePlan + `]}],"serve_variation":"on"}`, ReasonTargetingMatch},
		{"nested AND group, sibling leaf stays sensitive",
			`{"conditions":[{"logical_operator":"AND","clauses":[` + insensitivePlan + `,` + sensitiveCountry + `]}],"serve_variation":"on"}`, ReasonDefault},
		{"nested OR group, sensitive leaf fails but insensitive leaf matches",
			`{"conditions":[{"logical_operator":"OR","clauses":[` + sensitiveCountry + `,` + insensitivePlan + `]}],"serve_variation":"on"}`, ReasonTargetingMatch},
		{"deeply nested",
			`{"conditions":[{"logical_operator":"OR","clauses":[{"logical_operator":"AND","clauses":[` + insensitivePlan + `]}]}],"serve_variation":"on"}`, ReasonTargetingMatch},
		{"case_sensitive on a logical group is ignored",
			`{"conditions":[{"logical_operator":"AND","case_sensitive":false,"clauses":[` + sensitiveCountry + `]}],"serve_variation":"on"}`, ReasonDefault},
		{"rule-level false is ignored",
			`{"conditions":[{"attribute":"plan","operator":"equals","value":"pro"}],"serve_variation":"on","case_sensitive":false}`, ReasonDefault},
		{"rule-level false does not override condition true",
			`{"conditions":[{"attribute":"plan","operator":"equals","value":"pro","case_sensitive":true}],"serve_variation":"on","case_sensitive":false}`, ReasonDefault},
		{"rule-level true does not override condition false",
			`{"conditions":[` + insensitivePlan + `],"serve_variation":"on","case_sensitive":true}`, ReasonTargetingMatch},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			if got := evaluateRuleJSON(t, c.rule, ctx); got != c.want {
				t.Fatalf("reason = %v, want %v", got, c.want)
			}
		})
	}
}

func TestCaseInsensitiveConditionDoesNotAffectRolloutBucketing(t *testing.T) {
	// The bucketing hash must use the raw attribute, so changing only its case
	// must be able to change the bucket even when the condition ignores case.
	ruleFor := func(caseSensitive string) string {
		return `{"conditions":[{"attribute":"targetingKey","operator":"contains","value":"user"` + caseSensitive + `}],` +
			`"serve_variation":"on","rollout":{"percentage":50}}`
	}
	differs := false
	for i := 0; i < 200 && !differs; i++ {
		lower := map[string]any{"targetingKey": "user-" + strconv.Itoa(i)}
		upper := map[string]any{"targetingKey": "USER-" + strconv.Itoa(i)}
		a := evaluateRuleJSON(t, ruleFor(`,"case_sensitive":false`), lower)
		b := evaluateRuleJSON(t, ruleFor(`,"case_sensitive":false`), upper)
		sa := evaluateRuleJSON(t, ruleFor(``), lower)
		if a != sa {
			t.Fatalf("case_sensitive=false changed bucketing for lowercase key %d", i)
		}
		// Both keys satisfy the insensitive condition, so any difference comes from the raw-key bucket.
		differs = a != b
	}
	if !differs {
		t.Fatal("expected at least one targetingKey whose bucket depends on case")
	}
}

func TestCaseInsensitiveUsesToLowerNotFolding(t *testing.T) {
	if !evaluateStringOperator("equals", "ÄBC", "äbc", true) {
		t.Fatal("ÄBC should equal äbc case-insensitively")
	}
	if evaluateStringOperator("equals", "STRASSE", "straße", true) {
		t.Fatal("STRASSE must not equal straße (no full case folding)")
	}
	if evaluateStringOperator("equals", "ABC", "abc", false) {
		t.Fatal("case-sensitive equals must not fold")
	}
}

func TestJSToLower(t *testing.T) {
	cases := []struct{ in, want string }{
		{"ABC", "abc"},
		{"ÄBC", "äbc"},
		{"STRASSE", "strasse"},
		{"straße", "straße"},
		{"ΟΔΟΣ", "οδος"},
		{"Σ", "σ"},
		{"ΑΣ.", "ας."},
		{"ΑΣΑ", "ασα"},
		{"ΑΣ'Α", "ασ'α"},
		{"ΑΣ'", "ας'"},
		{"Α.Σ", "α.ς"},
		{"'Σ", "'σ"},
		{"ΑΣ ΑΣ", "ας ας"},
		{"İ", "i\u0307"},
		{"İSTANBUL", "i\u0307stanbul"},
		{"Α\u0301Σ", "α\u0301ς"},
		{"ΑΣ\u0301Α", "ασ\u0301α"},
		{"ΑΣʰ", "αςʰ"},
		{"ΑΣΣ", "ασς"},
		{"Α Σ", "α σ"},
		{"ΑΣ1", "ας1"},
		{"", ""},
		// Invalid UTF-8 is replaced with U+FFFD, as strings.ToLower does.
		{"A\xffΣ", "a\uFFFDσ"},
	}
	for _, c := range cases {
		if got := jsToLower(c.in); got != c.want {
			t.Errorf("jsToLower(%q) = %q, want %q", c.in, got, c.want)
		}
	}
}

func TestJSToLowerDefaultPathDoesNotAllocate(t *testing.T) {
	for _, in := range []string{"already lower", "straße"} {
		if allocs := testing.AllocsPerRun(100, func() { _ = jsToLower(in) }); allocs != 0 {
			t.Fatalf("jsToLower(%q) allocs = %v, want 0", in, allocs)
		}
	}
}

func TestCaseInsensitiveOperators(t *testing.T) {
	cases := []struct {
		operator string
		attr     any
		target   any
		// insensitive and sensitive are the expected results with case_sensitive false and absent.
		insensitive bool
		sensitive   bool
	}{
		{"equals", "PRO", "pro", true, false},
		{"not_equals", "PRO", "pro", false, true},
		{"contains", "οδος", "ΟΔΟΣ", true, false},
		{"contains", "ΟΔΟΣ", "οδος", true, false},
		{"starts_with", "HELLO world", "hello", true, false},
		{"ends_with", "hello WORLD", "world", true, false},
		{"in", "FR", []any{"fr", "de"}, true, false},
		{"not_in", "FR", []any{"fr", "de"}, false, true},
		{"not_in", "ES", []any{"fr", "de"}, true, true},
		{"has", []any{"Admin", "User"}, "admin", true, false},
		{"not_has", []any{"Admin", "User"}, "admin", false, true},
		{"not_has", []any{"Admin", "User"}, "guest", true, true},
	}
	for _, c := range cases {
		condition := map[string]any{"attribute": "attr", "operator": c.operator, "value": c.target}
		context := map[string]any{"attr": c.attr}
		for _, mode := range []struct {
			name            string
			caseInsensitive bool
			want            bool
		}{{"insensitive", true, c.insensitive}, {"sensitive", false, c.sensitive}} {
			if mode.caseInsensitive {
				condition["case_sensitive"] = false
			} else {
				delete(condition, "case_sensitive")
			}
			if got := evaluateCondition(condition, context, 0); got != mode.want {
				t.Errorf("%s(%v, %v) %s = %v, want %v", c.operator, c.attr, c.target, mode.name, got, mode.want)
			}
		}
	}
}

func TestCaseInsensitiveOnlyFoldsStringPairs(t *testing.T) {
	cases := []struct {
		name      string
		condition string
		context   map[string]any
		want      bool
	}{
		{"bool attr vs string target", `{"attribute":"a","operator":"equals","value":"TRUE","case_sensitive":false}`, map[string]any{"a": true}, false},
		{"string attr vs bool target", `{"attribute":"a","operator":"equals","value":true,"case_sensitive":false}`, map[string]any{"a": "TRUE"}, false},
		{"bool attr vs matching string target", `{"attribute":"a","operator":"equals","value":"true","case_sensitive":false}`, map[string]any{"a": true}, true},
		{"number attr vs number target", `{"attribute":"a","operator":"equals","value":5,"case_sensitive":false}`, map[string]any{"a": 5}, true},
		{"number attr vs different number target", `{"attribute":"a","operator":"equals","value":5,"case_sensitive":false}`, map[string]any{"a": 6}, false},
		{"exponent number vs string target", `{"attribute":"a","operator":"equals","value":"1E21","case_sensitive":false}`, map[string]any{"a": 1e21}, false},
		{"bool attr in list with string", `{"attribute":"a","operator":"in","value":["TRUE"],"case_sensitive":false}`, map[string]any{"a": true}, false},
		{"string attr in list with bool", `{"attribute":"a","operator":"in","value":[true],"case_sensitive":false}`, map[string]any{"a": "TRUE"}, false},
		{"string attr in mixed list", `{"attribute":"a","operator":"in","value":[1,"PRO"],"case_sensitive":false}`, map[string]any{"a": "pro"}, true},
		{"number attr in list", `{"attribute":"a","operator":"in","value":[1,2],"case_sensitive":false}`, map[string]any{"a": 2}, true},
		{"string attr in list with number-looking string", `{"attribute":"a","operator":"in","value":[1],"case_sensitive":false}`, map[string]any{"a": "1"}, true},
		{"not_in bool vs string", `{"attribute":"a","operator":"not_in","value":["TRUE"],"case_sensitive":false}`, map[string]any{"a": true}, true},
		{"has bool element vs string target", `{"attribute":"a","operator":"has","value":"TRUE","case_sensitive":false}`, map[string]any{"a": []any{true}}, false},
		{"has string element vs bool target", `{"attribute":"a","operator":"has","value":true,"case_sensitive":false}`, map[string]any{"a": []any{"TRUE"}}, false},
		{"has mixed array", `{"attribute":"a","operator":"has","value":"ADMIN","case_sensitive":false}`, map[string]any{"a": []any{1, "admin"}}, true},
		{"not_has bool element vs string target", `{"attribute":"a","operator":"not_has","value":"TRUE","case_sensitive":false}`, map[string]any{"a": []any{true}}, true},
		{"contains with number target", `{"attribute":"a","operator":"contains","value":12,"case_sensitive":false}`, map[string]any{"a": "ab12"}, true},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			if got := evalCondition(t, c.condition, c.context); got != c.want {
				t.Fatalf("matched = %v, want %v", got, c.want)
			}
		})
	}
}
