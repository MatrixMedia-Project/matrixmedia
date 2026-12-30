// SPDX-License-Identifier: Apache-2.0

package main

import (
	"strings"

	"github.com/pion/webrtc/v4"
)

// withoutRTCPComponent takes the candidates of ICE component 2 (RTCP) out of a client's
// offer. The switch always answers with rtcp-mux: everything goes over component 1, and the
// client reads nothing that arrives on component 2. Firefox offers it all the same and even
// answers checks there, and pion does not look at the component, so ICE could choose it: the
// checks pass, but the client ignores the DTLS hello and the connection never comes up.
func withoutRTCPComponent(offer webrtc.SessionDescription) webrtc.SessionDescription {
	var kept strings.Builder
	for _, line := range strings.SplitAfter(offer.SDP, "\n") {
		if strings.HasPrefix(line, "a=candidate:") {
			if f := strings.Fields(line); len(f) > 1 && f[1] == "2" {
				continue
			}
		}
		kept.WriteString(line)
	}
	offer.SDP = kept.String()
	return offer
}
