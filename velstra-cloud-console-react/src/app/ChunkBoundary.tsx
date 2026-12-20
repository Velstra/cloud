// A page whose code could not be fetched — a deploy replaced the build under
// an open tab, or the network dropped — says so and offers to try again,
// instead of taking the whole console down with it. Every lazily loaded part
// sits under one of these.

import * as surface from "@/components/ui/surface";
import { Component, type ReactNode } from "react";
import { Button } from "@/components/ui/button";

type Props = { children: ReactNode; label?: string; quiet?: boolean };
type State = { failed: boolean };

export class ChunkBoundary extends Component<Props, State> {
  state: State = { failed: false };

  static getDerivedStateFromError(): State {
    return { failed: true };
  }

  render() {
    if (!this.state.failed) return this.props.children;
    if (this.props.quiet) return null;
    return (
      <div className="grid content-start gap-3 p-6" role="alert">
        <p className={surface.banner({ tone: "failing" })}>
          <span className="min-w-0 flex-1">{this.props.label ?? "This page"} could not be loaded. The console may have been updated, or the connection dropped.</span>
        </p>
        <div className="flex gap-2">
          <Button size="sm" variant="outline" onClick={() => this.setState({ failed: false })}>Try again</Button>
          <Button size="sm" variant="ghost" onClick={() => window.location.reload()}>Reload the console</Button>
        </div>
      </div>
    );
  }
}
