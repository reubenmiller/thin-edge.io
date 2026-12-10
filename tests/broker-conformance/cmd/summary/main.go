// summary turns `go test -json` output of the conformance suite into a
// Markdown table of results per tier, for a CI job summary.
//
//	go run ./cmd/summary -title "tedge-broker" results.json >> "$GITHUB_STEP_SUMMARY"
//
// Tests are grouped by the part of their name between "Test" and the first
// "_" (TestJSRestart_Crash is in group JSRestart). Tests that relaxed or
// skipped a check for a known deviation of a reference broker (their log
// says "known deviation of") are listed under the table. It exits 1 when a
// test failed or no test result was found, so it can also gate a job.
package main

import (
	"bufio"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"sort"
	"strings"
)

type event struct {
	Action string
	Test   string
	Output string
}

type counts struct{ pass, fail, skip int }

// deviationMarker starts the log line of knownDeviation in the suite.
const deviationMarker = "known deviation of "

func group(test string) string {
	name := strings.TrimPrefix(test, "Test")
	if i := strings.Index(name, "_"); i > 0 {
		return name[:i]
	}
	return name
}

func summarize(r io.Reader, title string, w io.Writer) (failed bool, err error) {
	byGroup := map[string]*counts{}
	var failures []string
	deviations := map[string]bool{}
	seen := 0
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 1024*1024), 16*1024*1024)
	for sc.Scan() {
		var e event
		if json.Unmarshal(sc.Bytes(), &e) != nil || e.Test == "" {
			continue
		}
		if e.Action == "output" && strings.Contains(e.Output, deviationMarker) {
			top, _, _ := strings.Cut(e.Test, "/")
			deviations[top] = true
		}
		if strings.Contains(e.Test, "/") {
			continue
		}
		g := byGroup[group(e.Test)]
		if g == nil {
			g = &counts{}
			byGroup[group(e.Test)] = g
		}
		switch e.Action {
		case "pass":
			g.pass++
		case "fail":
			g.fail++
			failures = append(failures, e.Test)
		case "skip":
			g.skip++
		default:
			continue
		}
		seen++
	}
	if err := sc.Err(); err != nil {
		return true, err
	}
	names := make([]string, 0, len(byGroup))
	for n := range byGroup {
		names = append(names, n)
	}
	sort.Strings(names)
	fmt.Fprintf(w, "### Broker conformance: %s\n\n| Tier | Passed | Failed | Skipped |\n|---|---:|---:|---:|\n", title)
	var total counts
	for _, n := range names {
		c := byGroup[n]
		if c.pass+c.fail+c.skip == 0 {
			continue
		}
		fmt.Fprintf(w, "| %s | %d | %d | %d |\n", n, c.pass, c.fail, c.skip)
		total.pass, total.fail, total.skip = total.pass+c.pass, total.fail+c.fail, total.skip+c.skip
	}
	fmt.Fprintf(w, "| **total** | **%d** | **%d** | **%d** |\n\n", total.pass, total.fail, total.skip)
	if len(failures) > 0 {
		sort.Strings(failures)
		fmt.Fprintf(w, "Failed: %s\n\n", strings.Join(failures, ", "))
	}
	if len(deviations) > 0 {
		names := make([]string, 0, len(deviations))
		for n := range deviations {
			names = append(names, n)
		}
		sort.Strings(names)
		fmt.Fprintf(w, "Checks relaxed or skipped for a known deviation of the reference broker (see the test log): %s\n\n", strings.Join(names, ", "))
	}
	if seen == 0 {
		fmt.Fprintln(w, "No test results: the suite did not run (see the job log).")
		return true, nil
	}
	return total.fail > 0, nil
}

func main() {
	title := flag.String("title", "results", "heading of the table")
	flag.Parse()
	var in io.Reader = os.Stdin
	if flag.NArg() > 0 {
		f, err := os.Open(flag.Arg(0))
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(2)
		}
		defer f.Close()
		in = f
	}
	failed, err := summarize(in, *title, os.Stdout)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	if failed {
		os.Exit(1)
	}
}
