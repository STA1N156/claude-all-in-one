package pj

import "testing"

func TestNestedCommas(t *testing.T) {
	var w Buf
	w.ObjStart().Key("a").Str("x").Key("b").ArrStart().Int32(1).ObjStart().Key("c").Int64(2).ObjEnd().ArrEnd().Key("d").ObjStart().ObjEnd().ObjEnd()
	if got := w.String(); got != `{"a":"x", "b":[1, {"c":"2"}], "d":{}}` {
		t.Fatal(got)
	}
}

// agy 1.5.23 的 protojson:逗号后一个空格、冒号后无空格;Raw 资产里字符串内的逗号、转义引号不受影响。
func TestRawSpacesCommasOutsideStrings(t *testing.T) {
	var w Buf
	w.ObjStart().Key("t").Raw([]byte(`{"a":"x,y","b":["q\",z",1],"c":{"d":"\\","e":2}}`)).Key("n").Int32(3).ObjEnd()
	want := `{"t":{"a":"x,y", "b":["q\",z", 1], "c":{"d":"\\", "e":2}}, "n":3}`
	if got := w.String(); got != want {
		t.Fatalf("got  %s\nwant %s", got, want)
	}
}

func TestStringEscapingLikeProtojson(t *testing.T) {
	got := string(AppendString(nil, "<a&b>\n\t\"q\"\\ — \x01\x7f"))
	want := `"<a&b>\n\t\"q\"\\ —` + " " + `\u0001` + "\x7f" + `"`
	if got != want {
		t.Fatalf("got %s want %s", got, want)
	}
}

func TestDoubleFormatting(t *testing.T) {
	cases := map[float64]string{
		9007199254740991:  "9007199254740991",
		-9007199254740991: "-9007199254740991",
		1:                 "1",
		0.5:               "0.5",
		1e21:              "1e+21",
		1e-7:              "1e-7",
		0:                 "0",
	}
	for in, want := range cases {
		if got := string(AppendDouble(nil, in)); got != want {
			t.Errorf("%v → %s, want %s", in, got, want)
		}
	}
}
