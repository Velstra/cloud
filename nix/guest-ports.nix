# What Fabric's agent and the node agent of one machine have to agree on about the
# ports of guests. Both units take it from here as their environment.
{
  # How the taps of guests begin. The node agent names them so, and Fabric's agent
  # closes every interface of such a name that no configuration has named yet. It
  # is the same on all nodes, or guests cannot be moved between them.
  VELSTRA_TAP_PREFIX = "vt";
  # Written before Fabric's agent starts, if it can say whether a port is filtered:
  # the socket where the node agent asks it.
  VELSTRA_FABRIC_AGENT_SOCKET_FILE = "/run/velstra-fabric-agent-socket";
}
