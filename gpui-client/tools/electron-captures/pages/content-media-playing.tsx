// The GPUI client's `content-media-playing` (`--size 1280x3400`): the attachments channel with "A clip"
// playing in its card from a real clip of its fixture frame (`decibell-content-fixture` writes it),
// paused at 0:05 so the shot is still, the controls up. The app mounts the player at its layout's level.
import fixture from "./fixtures/content-attachments.json";
import PersistentVideoLayer from "@app/features/chat/PersistentVideoLayer";
import { ContentPage, playVideo, type ContentFixture } from "./_content";

export default function Page() {
  return (
    <>
      <ContentPage />
      <PersistentVideoLayer />
    </>
  );
}
export const size = { width: 1280, height: 3368 };
export const setup = () => playVideo(fixture as unknown as ContentFixture, "match-point.mp4", 5);
