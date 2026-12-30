# What Fabric's agent and the node agent of one machine have to agree on about the
# ports of guests. Both units take it from here as their environment.
#
# `keptIn` is a directory of this machine alone that outlives a reboot.
{ keptIn }:
{
  # How the taps of guests begin. The node agent names them so, and Fabric's agent
  # closes every interface of such a name that no configuration has named yet. It
  # is the same on all nodes, or guests cannot be moved between them.
  VELSTRA_TAP_PREFIX = "vt";
  # Written before Fabric's agent starts, if it can say whether a port is filtered:
  # the socket where the node agent asks it. It is still there after a reboot, so a
  # node waits for that agent also when the agent does not get as far as this.
  VELSTRA_FABRIC_AGENT_SOCKET_FILE = "${keptIn}/velstra-fabric-agent-socket";
}
