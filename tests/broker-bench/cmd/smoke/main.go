// smoke checks that a running broker delivers MQTT messages, on platforms
// where the conformance suite does not run:
//
//	smoke -mqtt 127.0.0.1:1884
package main

import (
	"flag"
	"fmt"
	"os"

	"github.com/thin-edge/thin-edge.io/tests/broker-bench/mqttraw"
)

func main() {
	addr := flag.String("mqtt", "", "address of the broker's MQTT listener")
	n := flag.Int("msgs", 50_000, "messages per check")
	flag.Parse()
	for _, check := range []struct {
		name       string
		qos        byte
		persistent bool
	}{
		{"QoS 0", 0, false},
		{"QoS 1", 1, false},
		{"QoS 1, persistent session", 1, true},
	} {
		rate, lost, err := mqttraw.Run(*addr, *n, 128, check.qos, 4, 1, 1000, check.persistent)
		if err == nil && lost > 0 {
			err = fmt.Errorf("%d of %d messages lost", lost, *n)
		}
		if err != nil {
			fmt.Fprintf(os.Stderr, "%s: %v\n", check.name, err)
			os.Exit(1)
		}
		fmt.Printf("%s: %.0f messages/s, none lost\n", check.name, rate)
	}
}
