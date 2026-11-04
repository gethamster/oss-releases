import dagger
from dagger import dag, function, object_type

@object_type
class ReleaseFixture:
    @function
    def build(self, platform: str) -> dagger.Directory:
        return dag.directory().with_new_file("hello.txt", contents=f"Hello from {platform}\n")

    @function
    async def test(self, platform: str) -> str:
        result = await self.build(platform).file("hello.txt").contents()
        if result != f"Hello from {platform}\n":
            raise ValueError("wrong artifact")
        return "passed"
